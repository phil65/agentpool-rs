# Scripts in `agentpool-mcp`

Status: step 1 is built (2026-12-28), with the server's own events: `src/scripts.rs`, `src/scripts.js` and `src/events.rs` of
`agentpool-service`. See [docs/site/scripts.md](site/scripts.md). To do: MCP events. What was
decided while building is [below](#decided-while-building).

An agent writes a small program that runs on the server: it prompts agents, waits, decides, and goes on, without
a model that spends tokens on waiting. A [hook](hooks-plan.md) is "when this happens, run that"; a script is "do
this, wait for that, decide, go on".

```js
const answers = await Promise.all(["codex", "claude"].map(agent => ask({ agent, prompt, schema })))
if (answers.every(it => it.value.approved)) return "ok"
return await ask({ agent: "codex", prompt: `Settle this: ${JSON.stringify(answers)}`, worktree: true })
```

With events:

```js
const built = await event("turn_ended", it => it.agent === "codex")
const review = await ask({ agent: "claude", prompt: `Review this: ${built.text}`, schema })
if (!review.value.approved) await ask({ agent: "codex", session: built.session, prompt: review.text })
```

## Why

- The plan is written once. Loops, branches and waiting cost nothing then, and intermediate results don't go
  through the context of the agent that asked.
- With the shared server (`agentpool-mcp serve`) it goes on when the client that started it is gone.
- Any vendor's agent can use it.

## Why maybe not

- An agent can already write a shell or Python script, or call `ask_agent` several times. The script has to be
  clearly better than both: that is what the first version has to show.
- Some clients have something like it built in, such as the workflows of Claude Code.
- With tools of other MCP servers in it, this becomes a framework, with their logins, errors and versions.

## Next to MCP

Looked at on 2026-12-28. This needs no [extension](https://modelcontextprotocol.io/extensions/overview) of MCP: an extension is
for what both sides have to understand, and `run_script` is a tool like any other. It uses two that exist: Tasks (beta, to
become part of the core) and Events (beta).

- MCP sees programs that call tools ("code mode") as the
  [client's work](https://modelcontextprotocol.io/docs/2026-07-28/develop/clients/client-best-practices#programmatic-tool-calling-/-code-mode):
  it has the tools of all servers, the logins and the user's permission. Nothing found about scripts on the server. A
  proposal for chains of tool calls ([SEP-1610](https://github.com/modelcontextprotocol/modelcontextprotocol/issues/1610)) was closed
  as dormant.
- So what a client with code mode can do itself (ask several, compare, ask again) is no strong reason for us. What it can't:
  go on for hours without the client, and wait for events. That makes the events the interesting part.
- What helps those clients at once: tools with an `outputSchema`, as their programs get types from it.

## Engine: psychoscript

[psychoscript](https://github.com/anomalyco/psychoscript) is JavaScript (and TypeScript), native in Rust and on crates.io.
We use its JavaScript version in formhouse and formmotion.

- A program can only do what it gets as functions: no files, network, processes or timers of its own.
- A run that waits can be saved to bytes and resumed later. **Only by the same build**: an update of
  `agentpool-mcp` makes saved runs worthless. So either the server waits for them, or they start again.
- It adds 10.6 MB to the release binary (56.3 to 66.9 MB, without `locale`) and 39 packages.
- A run is cancelled by dropping its future. One step that computes can't be interrupted (the match of a regular expression can take
  for ever), and then dropping blocks. So each script has a thread of its own that nobody waits for.

Others: Monty (Python, in agentpool) and bashkit (shell, in agentpool, more for files).

## Step 1 in detail

### The tool

`run_script`: `code`, `args` (any JSON, in the program as `args`), `cwd`. A background task like `ask_agent`. The result is what
the program returns, with its log; an error has the line. The description has all functions in short, so that an
agent writes it right without other docs.

`running_prompts` also lists the scripts (ID, who started it, since when, what it waits for; the ended ones for a day), `cancel_prompt`
cancels one, and `run_script` with an `id` waits for one that is there. So a client that was gone finds its result.

### What a program can use

| | |
|---|---|
| `ask({…})` | the parameters of `ask_agent`, also `pick`, `schema`, `worktree`. Returns the answer as an object: text, the value after the schema, agent, session, worktree. Throws if it fails |
| `agents({…})`, `sessions({…})` | `agent_info` and `past_sessions`, as objects |
| `event(name, filter, {timeout})` | waits for the next event that fits. `name` can be several; `filter` is a function. After the timeout: `null` |
| `emit(name, data)` | sends an event to all scripts |
| `sleep(ms)`, `console.log` | |

Several at once with `Promise.all`, as usual.

### Events

| Name | Data, next to agent, session, folder |
|---|---|
| `turn_ended` | why, the whole answer |
| `question` | what the agent asks: a permission, a form |
| `tool_call_ended` | the whole call |
| `agent_started`, `agent_ended` | why it ended |
| own names | what the script gave, and which script |

- Chunks of text are not events: the hooks are for that.
- A script gets the events from its start on, in order, also those that came while it did something else. Without that,
  `event` after an `ask` would miss what the `ask` has caused. The queue has a limit; what falls out is said in the log.
- An event says which script caused it, so that a script can leave out its own.
- They come from the agents that `agentpool-mcp` runs, not from those of the app.

### Who answers an agent's questions

In this order: the program, if `ask` has a function `onQuestion` and it gives an answer; a connected client, as with `ask_agent`; else the
question stays open until a client comes back. The server neither allows nor refuses anything by itself.

### What has to change

Looked at in the code (2026-12-28):

- **Fits**: `Agents` is shared by all clients and knows nothing of MCP; its `ask` takes anything that is a `User` (who answers
  questions), so a script can be one; `Prompts` lists and cancels running prompts, the pattern for scripts; all that an agent reports goes
  through `State::apply`, the place to take the events from.
- **Tasks belong to the client**: `Server::leave` ends them all, which is right for prompts. Scripts belong to `Agents` instead; the
  task of the client only waits for them. Cancelling the task cancels the script, a client that is just gone does not.
- **Without the shared server** (`agentpool-mcp serve`) the process ends with its client, and so do its scripts. The description says so.
- **Events**: a small distributor in `Agents`, one queue for each script.
- **Results as objects**: scripts use the answers before `agentpool-service/src/agents.rs` turns them into text for MCP.
- Give the tools an `outputSchema` in the same go: clients with code mode get types from it.

### Order of work

1. `run_script` with `ask`, `agents`, `sessions`, cancelling, scripts that outlive their client, the list.
2. Events, `onQuestion`.
3. Docs page with tested examples.

### Decided while building

- **One new tool.** Listing and cancelling are in `running_prompts` and `cancel_prompt`: an agent that wants to know what runs
  gets all of it. (`running` and `cancel` would now be the better names.)
- **`run_script {id}`** is also how open questions reach a client that comes back, or another one: its task waits for the script and gets
  the questions as elicitations, as any task does. Several can wait for the same script; the first answer counts. Cancelling such a
  task only ends the waiting.
- **No `outputSchema`** for now. With one, each result needs a `structuredContent`. Clients show either that or the text: with an
  answer in both, some get it twice and others as escaped JSON. `run_script` returns any JSON, so its schema would say nothing.
  Better for the tools that give JSON anyway (`agent_info`, `past_sessions`), as a change of its own.
- A client without tasks waits in the call. If it cancels the call, the script ends; if it is gone, the script goes on.
- `value` is the data after a schema. `ask` with `pick.count` gives `{answers, about}`. Added: `result(id)`, `script`, `args` and `cwd` in the
  program.
- `event` leaves what does not fit in the queue, so that another `event` can take it later. A queue holds 1,000 events or 8 MB.
- An event is flat, `{name, agent, session, …}`; as an MCP event its `name` goes next to the rest as `data`.
- `turn_ended` also comes for cancelled and failed prompts. There is none if no session could be opened.
- A wrong answer of `onQuestion`, or an error in it, cancels the prompt and fails the `ask`: anything else would leave the agent waiting.
- Prompts that still run when the program ends are cancelled and named in the log.
- Limits: 256 MB of memory for a program, 16 MB for its result (40 KB shown), the last 200 results or 64 MB. None for the time.

## Later

- **MCP events**, when they are in the MCP libraries: waiting for those of other servers, and the own ones sent out unchanged. If each of
  them should go out is open: `turn_ended` and what scripts emit surely, `tool_call_ended` may be too much. An event that a client
  does not understand wakes nobody, so the result of the task stays the way back.
- A script as what a hook starts. Scripts that are saved while they wait and go on after a restart.
- **Tools of other MCP servers** as functions. This is where it becomes a framework; only with a real need.

## Open

- The app's view of the shared server does not show scripts yet.
- Saved scripts with a name that agents can call again, next to `hooks.json`.
- If the tools of other servers come, the script host could be a crate of its own.
- What a script may do without a question: it can start many prompts. As with `ask_agent`, nothing is limited unless
  the user wants it.
