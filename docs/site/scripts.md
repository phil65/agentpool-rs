# Scripts

A script is a small JavaScript program that runs on the server `agentpool-mcp`: it prompts agents, waits, decides
and goes on. An agent writes it and starts it with the tool `run_script`. While it waits no model runs, and only what it
returns goes into the context of the agent that started it.

A [hook](hooks.md#saved-programs) can also start a saved program when a message matches its filter.
Save the program as a `.ts` or `.js` file in `scripts/` beside `agents.json`. Hook programs get the whole
hook input as `args` and return an answer to the hook.

```js
const schema = { type: "object", properties: { ok: { type: "boolean" }, why: { type: "string" } }, required: ["ok", "why"] }
const prompt = "Review the last commit for bugs."
const both = await Promise.all(["codex", "claude"].map(agent => ask({ agent, prompt, schema })))
if (both[0].value.ok === both[1].value.ok) return both.map(it => it.value)
return (await ask({ agent: "gemini", prompt: `Settle this: ${JSON.stringify(both.map(it => it.value))}` })).text
```

## The tool

| Parameter of `run_script` | |
|---|---|
| `code` | the program. `await` and `return` work at the top, and types (TypeScript) are allowed |
| `name` | a saved program from `scripts` instead of inline `code`. For ordinary calls a file in the repo's `.agents/scripts/` takes precedence over the user's |
| `args` | any JSON for inline code, or one object with the inputs and options of a saved program |
| `cwd` | the folder agents work in if an `ask` names none, in the program as `cwd`. Without: the client's |
| `id` | instead of all these: a script that is there already. Waits for its end and returns its result |

The result is what the program returns, the script's ID and the last lines of its log. An error has the line:

```text
Error: out of quota
session: 01a2b3
    at <program>:4:22

> 4 | const review = await ask({ agent: "claude", prompt })
```

## Prompt programs

To route review requests to Claude, save this as `scripts/route.ts` beside `agents.json`.

```ts
export const meta = {about: "Send reviews to Claude", on: "prompt"}
export default function(request) {
    if (request.session || request.fork || request.pick) return
    if (request.prompt.startsWith("Review ")) request.agent = "claude"
    return request
}
```

The server runs these programs before checking each `ask_agent` request, including follow-ups,
forks, queued prompts and steering. This includes `ask` in scripts and hook programs.
Only files in your own `scripts/` folder run automatically. The server also looks up their
named children there, even if a repository has a file of the same name.
The `scripts` tool lists `on` as an array and reports unknown triggers. You can also write
`on: ["prompt"]` in the file.

- The first argument and `args` contain the complete request as supplied, even if the program
  declares `input`. For a script's `ask`, omitted fields such as `cwd` stay omitted. The global
  `cwd` gives the resolved folder and `set` holds the defaults of `options`.
- Return the whole request. Returning nothing or `null` discards local edits. Programs run in
  name order and each sees the previous result. A thrown error or invalid request fails the ask
  and names the program. The usual restrictions on an existing session still apply.
- The answer lists changed fields by name, for example `changed by route: agent, options`.
  A script's `ask` gets those lines in `changed`. Known keyring values appear as `[keyring]`.
  Leave a masked value unchanged at the same path to pass the real value to the agent.
- An `ask` made by a prompt program or any script it starts skips prompt programs. Answer
  questions with `onQuestion`. The server cancels unanswered questions.
- Cancelling the ask stops its program. There is no separate timeout. Find the run in
  `running_prompts` and follow it with [`script_trace`](#watching-a-script). Its `origin.prompt`
  identifies the caller by `client`, `task` or `script` where known. Prompt runs and their children
  have a separate history of up to 20 ended scripts, 8 MiB total, for up to a day.

## Queue program

The server keeps two lists of prompts, `waiting` and `running`, and decides which waiting prompt
starts next by running a saved program with `meta.on: "queue"`. The built-in default allows up to
5 concurrent prompts per agent, first come, first served, and falls back to one at a time across
all agents when less than 10% of memory is available:

```ts
export const meta = { about: "A few at once per agent, first come, first served", on: "queue" }
export const options = {
  most: { type: "integer", minimum: 1, maximum: 50, default: 5, description: "At once per agent" },
}

export default function ({ waiting, running, machine }, set) {
  // Short of memory: one after the other.
  if (running.length && machine.memory?.available < 0.1 * machine.memory?.total) return
  return waiting.find((one) => running.filter((other) => other.agent === one.agent).length < set.most)
}
```

Save a file with `on: "queue"` (for example `scripts/queue.ts` beside `agents.json`) to replace
the default. The `scripts` tool shows the active queue program, any ignored extra user queue files,
and the default source to copy.

- Only files in your own `scripts/` folder count; repository files in `.agents/scripts/` never run
  automatically. If several user files declare `on: "queue"`, the first in alphabetical name order
  wins and the rest are noted as ignored in `scripts`.
- The function receives `({ waiting, running, machine }, set)` and no host tools or `await` calls,
  with a 100 ms time limit, 16 MB heap limit, and 64 KB result limit. It runs one call at a time
  when a prompt arrives, when one ends, and every two seconds while any wait. Return a waiting
  prompt object, its `id`, or nothing (`null`/`undefined`) to keep waiting. Returning a prompt
  starts it and calls the function again until it returns nothing.
- Each entry in `waiting` and `running` has `id`, `agent`, `model` (if known), `prompt` (first
  words), `cwd`, `client`, `script` (if from a script), and `seconds` in that state. Running
  entries also include `waits_for_answer`. Keyring secrets are masked as `[keyring]`.
- `machine` provides `cpus`, `load` (1-minute load average where available), `memory` (`total`
  and `available` in bytes), and on Linux `pressure` (`some` and `full` `avg10` percentages from
  `/proc/pressure/memory`). Unavailable fields are omitted.
- What does not wait: steering into a running turn (`delivery: "steer"`), prompts typed by a person
  in the app, and nested prompts that a running turn may wait on (asks from hooks, prompt programs,
  `onQuestion` handlers, or an agent's own `agentpool-mcp` client and its scripts). A follow-up in
  a free session does wait. With `pick.count`, each picked prompt takes a place of its own.
- `running_prompts` and MCP task status messages show waiting prompts with `queued: true`, their
  `id`, and their 1-based `place`. Cancelling the prompt (including `cancel_prompt` by `id`),
  script, client, or server removes it.
- Files whose declarations cannot be read or parsed, or that combine `prompt` and `queue` in
  `meta.on`, are reported in `scripts` and skipped. If the active queue program fails to compile,
  throws, times out, or returns an invalid value, all waiting prompts start immediately (fail-open)
  and the error is shown as `queue_error` in `running_prompts` and `queue.error` in `scripts` until
  the file is changed or removed.

## What a program can use

| | |
|---|---|
| `ask({agent, prompt, …})` | prompts an agent, with the parameters of `ask_agent`: also `pick`, `session`, `delivery`, `schema`, `worktree`, `files`, `options`, `meta`. Gives [an answer](#answers), throws if it fails |
| `folder({from})` | creates a [run folder](#run-folders) with a `path`, `keep()` and `restore(id)`. Omit `from` to start empty |
| `event(names, filter, {timeout})` | waits for the next [event](#events) that fits |
| `emit(name, data)` | sends an event to all scripts |
| `agents({…})` | what `agent_info` says, as an object. Use `agents({measures: true})` for `{measures, min_only}` without starting agents. |
| `sessions({…})` | what `past_sessions` finds, as an object |
| `result(id)` | what another script has returned |
| `say(text)` | tells the agent that started the script something [before the end](#say-something-before-the-end) |
| `show(data)` | displays text, JSON or a picture by file in the [trace](#watching-a-script). The handle has `.update(data)` |
| `sleep(ms)` | |
| `console.log(…)` | the last 16 KB come with the result |
| `args`, `cwd`, `script` | the parameters, and the script's own ID |

For individual file operations, network access and processes, use agents or tools.

To weigh several measures in one call, use `await agents({pick: {best: "-price", min: {coding_agent: 50}, max: {price: 5}, all_values: true}})`.
This lists qualifying models cheapest first, with every known measure in each model’s `values`.
By default, `values` and the sources cover only the measures used by `best`, `min` and `max`.
[Pick](https://github.com/phil65/agentpool-rs/tree/main/crates/agentpool-mcp#pick) uses the mean of base input and output USD per million tokens and asks for fresh quota only with `min.quota`.

### Answers

`ask` gives an object:

| Field | |
|---|---|
| `agent`, `session` | who has answered; give the `session` to another `ask` to go on in it |
| `text` | the answer |
| `value` | with a `schema`: the data |
| `worktree` | with `worktree`: its `folder`, and the `commits` and `diff` in it, or `removed` if nothing was changed |
| `media` | pictures and sound in the answer, a list of `{type, bytes, file}`, and then the last 10 that tools have returned, with the title of the call as `from`. `media_left_out` is how many more there were. The [files](https://github.com/phil65/agentpool-rs/tree/main/crates/agentpool-mcp#pictures-and-sound) stay for a week; `files` of another `ask` takes them |
| `usage` | what the agent tells of it: `context` and `context_size` of the session in tokens, `tokens` used by this prompt, `session_cost` and its `currency`. [More](https://github.com/phil65/agentpool-rs/tree/main/crates/agentpool-mcp#what-a-prompt-has-used) |
| `permissions_allowed` | how many permissions the agent got without a question, if you have [set that](https://github.com/phil65/agentpool-rs/tree/main/crates/agentpool-mcp#permissions) for it |
| `changed` | fields changed by [prompt programs](#prompt-programs), one line per program |
| `picked` | with a single `pick`, who was picked and why |
| `model`, `values` | with a `pick`, the chosen model and the measures that counted, or all known measures with `pick.all_values` |
| `stopped_early` | why, if the agent has stopped before it was done |
| `delivered` | `steered` with `delivery: "steer"` into a running turn: there is no `text` then, it comes with the answer of the prompt that runs |

With `pick.count` it is `{answers: […], about}`, where one that failed has an `error`.

## Run folders

Give an agent a fresh folder to work in. Keep a state before trying a change, then go back to
it at the same path. This works in hook and prompt programs too.

```js
const dir = await folder({from: "/abs/path"})   // from is optional
await ask({agent: "codex", cwd: dir.path, prompt: "…"})
const before = await dir.keep()
await ask({agent: "codex", cwd: dir.path, prompt: "…"})
await dir.restore(before)
```

### What the agent starts with

`await folder()` starts empty and needs no Git. A relative `from` starts at the script's `cwd`.
Outside a Git work tree the server copies all files, including dotfiles, skipping nested `.git`
metadata. The copy preserves symlinks and executable files.

When `from` is in a Git work tree, the server copies the whole work tree from its root. The agent
gets an independent repository with the history of the current commit, on the same branch or
detached at the same commit. This works even when the source is a linked worktree. There are no
remotes or shared Git objects, and a commit in the copy leaves the source alone.

- The copy includes tracked and untracked files as they are on disk, skipping ignored untracked
  files. Deletions stay deleted. The index starts at `HEAD`, so staged edits appear unstaged,
  newly added files appear untracked and changes present only in the index are lost.
- Checked-out submodules and nested repositories contribute working files only. The server
  does not initialize submodules or copy their Git metadata.

### Keeping and restoring a state

`keep()` returns a string ID derived from the list of entries. Use it in the folder that saved it.
The state includes ignored files, empty directories, symlink targets and every `.git`, including
repositories an agent creates with `git init`. Files retain their exact bytes, modification times
and permission bits (the read-only flag on Windows). Git filters and line ending rules have no effect.
The server skips sockets, pipes and devices. It does not preserve hard-link relationships, extended
attributes, ACLs or owners. An unreadable file fails the keep with its path.

`restore(id)` brings back deleted files, removes later entries and restores changed contents and
metadata. It leaves equal files alone and keeps the working directory in place. Both operations
treat symlinks as links and never descend into them.

Use one state at a time in each folder. Wait for agents and background processes to finish writing
before keeping or restoring. There is no lock against concurrent changes, and a restore can leave
partial changes on error. A program can make several independent folders. A run folder does not
sandbox the agent.

### Storage and lifetime

Under `run-folders` in the server's state directory, each folder has a `work` directory and a
`states` store beside it. States in that store share identical file contents by SHA-256.
The trace shows the path on `folder`, the ID on `keep` and both as inputs to `restore`.

Clients can inspect files after the run. The server removes the folder and its states when it
[forgets the script](#how-long-it-runs). Each server holds a file lock while it owns its folders.
On its first `folder()` call a new server cleans up leftovers from servers that ended or crashed.

## Watching a script

Call `script_trace` with `{"id":"script-3fa9c1d2"}` using an ID from `running_prompts` or the result of `run_script`.
This works for saved programs, inline code and hook programs, including when you join later. Each reader has its own cursor.

- The first page (`after` omitted or zero) includes `source`, the text as given or the file as it was when the run started,
  its `source_hash` (lowercase SHA-256 of the original UTF-8 bytes before masking), and `origin` with the `script` and, when known, its `client`, the `hook` that started it and the `session` that set the hook off.
- `entries` are in order of `seq`, starting at 1. Pass `next` as `after` for the entries after that number.
  Add `wait` in milliseconds to wait for a new entry or the end. The default is to return immediately.
- `state` is `running`, `finished`, `failed` or `cancelled`. Pages hold up to 512 KiB of entries.
  Keep reading until a page is empty and the script has ended.
- A call starts with `id`, `name`, one-based `line` and `column` when available, `start` and `input`.
  Its second entry repeats the ID and adds `end` and either `result` or `error`. Times are in UTC.
  Calls can overlap. An error is recorded even if the program catches it.
- `ask` on the second entry gives the resolved `agent`, `model`, `session` and token `usage` as far as known.
  For example, `{"input":1200,"output":100,"cache_read":1000,"cache_write":40}`. Cached counts are part of input.
  Unknown counts are absent. For several agents in one pick, `ask` is a list in answer order.
  A call that started another program has `run.script` with the child's ID.
- Clients of a shared server can read each other's traces. Keyring values are masked. Other text, including source
  and prompts, is visible. Pictures and sound from agents and tools remain files.
- `cut` names shortened values such as `["input.prompt"]`. Text is cut at 4 KB and large objects at 40 KB.
  A script that logs indefinitely keeps the latest 32 MiB of entries. A gap in `seq` shows where older entries were dropped.

Use `const status = show("Looking …")` and later `status.update({found: 3})` or `status.update(answer.media[0])`.
Each makes one entry with `name: "show"`, the same `id` and the new `data` at its own line. The viewer can replace
the previous display in place. Both calls are synchronous and need no viewer. Give a value, including `null` if wanted.
A run can show or update up to 1,000 times.

### Visits and probe convention

A `visit` identifies one function invocation or loop round. Its `parent` is the enclosing visit. Both are positive
integers local to a run. The root is 1 and has no parent. Both entries of a host call carry the same fields.

For example, in `agents.map(agent => build(agent))`, each invocation of the arrow gets its own visit. The first
two entries for one agent might look like this.

```json
{"seq":1,"name":"visit","visit":2,"parent":1,"via":"inline","step":"s1","line":1,"column":12,"args":["codex"]}
{"seq":2,"name":"visit","visit":3,"parent":2,"via":"call","function":"build","step":"s2","line":1,"column":21,"args":["codex"]}
```

- A `visit` entry precedes the first traced work inside the function. `via` tells you how to read its parent and location.
  With `call`, the parent called the helper and `step`, `line` and `column` identify that call. With `inline`, the parent
  created the callback and the location identifies its function expression. With `entry`, the engine invoked the
  saved default export from the root and the location identifies its definition. `function` gives the name when known.
- `args` holds values of simple declared parameters in order. References are kept until the first trace, so objects
  reflect their contents at that point. Omit the list for defaults, rest, destructuring, over 32 parameters, non-JSON
  values, accessors, cycles or data beyond the copy budget (128 values, eight levels, 65,536 UTF-16 units of keys
  and text). Mask and shorten as for call inputs.
- Number instrumented calls in syntax tree preorder, assigning a number to each enclosing function or control point
  just before its first call, outermost first. Use one sequence `s0`, `s1`, … for `step`. Helpers and ordinary JavaScript
  calls can consume numbers without producing entries. Only identical source promises the same steps. Use the source
  texts to relate steps across edits.
- Mark a call with its step and lexical visit after evaluating its arguments. A direct helper consumes its caller's
  mark on entry. An inline callback such as `.then(x => show(x))` closes over its creating visit. Both keep a fresh
  visit locally across awaits. A host wrapper reads the mark synchronously and checks the call position.
- A loop body gets a fresh visit per round. Each taken `if` or `else` arm and entered `catch` keeps the enclosing
  visit. Report `round`, `branch` and `catch` once before the first traced call inside them, including through helpers.
  Paths without traced calls are silent. Columns are one-based UTF-16 positions. Locations point to the loop keyword,
  start of the chosen arm, `catch` keyword or start of the call.
- Direct calls to functions declared by name or assigned directly to an unmodified binding work, including
  async functions, arrows and saved default exports. Loops include `for`, `for…in`, `for…of`, `while` and `do…while`.
  Only `if` and `else` produce branch entries.
- When the caller is unknown, the trace keeps the call alone, omitting `visit`, `parent` and `step`. This includes
  named callbacks passed on (`agents.map(build)`, `.then(f)`), indirect helper calls through aliases or methods,
  generators, parameter initializers, loop headers, switch bodies, optional chains, calls ending in a spread
  and zero-argument member calls. Imports, references to `require` or a rewrite exceeding the compiler limits
  disable visits for the run. Function source introspection such as `String(f)` can show the inserted probes.

## Events

`event` waits for something that happens on the server, whichever client or script has caused it.

| Name | Data |
|---|---|
| `turn_ended` | a prompt is done: the fields of [an answer](#answers), or `error`; `usage` and `permissions_allowed` also if it was cancelled |
| `question` | an agent asks something, see [below](#questions-of-agents) |
| `tool_call_ended` | `call`, `title`, `kind`, `status`, `input`, `output`, `text`, `diff`, `files`, and `subagent` if one has made it |
| `agent_started`, `agent_ended` | `agent`, and for its end the `reason` |
| `wait_ended` | `id`, `label` and `answer` of a [server wait](tools.md#waiting-for-a-result), including timeouts and cancellations |
| any other | from `emit`: `data`, and the `script` that has sent it |

An event is one object with its `name` and these fields. The first three also have `agent`, `session`, `cwd`, the `client` whose
prompt it is, and the `script` if one has asked.

- The first argument is a name or a list of names; without, any event counts. The second is a function that says whether an event
  fits. After the `timeout` (milliseconds) `event` gives `null`; without one it waits as long as it takes.
- Events from the start of the program on wait until they are taken, oldest first. So none is missed between two calls, and
  one that did not fit is still there for the next call. At most 1,000 events or 8 MB wait; the log says if older ones were
  dropped. Texts are cut at 100 KB, and `emit` takes 8 MB at most.
- A script also gets the events it has caused itself. `it.script !== script` leaves them out.
- They come from the agents that `agentpool-mcp` runs, not from those of the app, and with `agentpool-mcp serve` from all clients.
  Text that is still being written is no event.

## Questions of agents

If an agent asks for a permission or something else, the function `onQuestion` can answer:

```js
const { text } = await ask({
  agent: "codex",
  prompt: "Fix the failing tests.",
  onQuestion: question => {
    if (question.command?.startsWith("cargo test")) return true
    console.log("left to the user:", question.message)
  },
})
return text
```

| `kind` | Also has | Answer |
|---|---|---|
| `permission` | `options` (`id`, `name`, `allows`), `command` if it wants to run one, `tool` (`title`, `kind`, `input`, `files`) | the `id` of an option, `true` to allow it once, `false` |
| `form` | `schema` | an object that fits, `false` to decline |
| `link` | `url` | `true` once it was opened, `false` |

What an agent with `"permissions": "allow"` in `agents.json` asks permission for is allowed before it gets here. With
`permissions: "ask"` in `ask`, `onQuestion` gets it all the same.

All have `agent`, `session` and `message`. If there is no function, or it returns nothing, the question goes to the user of the client that waits
for the script. If there is none, it stays open until a client calls `run_script` with the script's `id`. The
server itself never says yes or no. `running_prompts` shows the open questions.

## Say something before the end

```js
const schema = { type: "object", properties: { ok: { type: "boolean" }, why: { type: "string" } }, required: ["ok", "why"] }
for (const [i, folder] of args.folders.entries()) {
  const { value } = await ask({ agent: "claude", cwd: folder, prompt: "Do the tests cover the last commit?", schema })
  if (!value.ok) say(`${folder} (${i + 1} of ${args.folders.length}) has gaps: ${value.why}`)
}
```

`say` is for the agent that started the script, `show` for a person who watches it, `console.log` for later. What it says
always comes with the result, too. Whether it comes earlier depends on the client:

- **Claude Code** (on Linux and macOS) gets it in the session's
  [inbox](https://code.claude.com/docs/en/cross-session-messaging#the-sessions-inbox-socket): between two steps if Claude is
  busy, else as a new turn. It shows it as a message from another session. A session that bypasses permission prompts asks
  you first, unless `crossSessionInbound` is `accept` in your Claude Code settings.
- **Other clients** show it as the status of the task, if they show one.

What a script started by another one says goes to whoever started the first. Who waits for it with its `id` gets all of it
with the result. At most 100 times, 4,000 bytes each; the result has the last 16 KB. Hooks and prompt programs have nobody
to tell.

## How long it runs

- A script belongs to the server. With [`agentpool-mcp serve`](https://github.com/phil65/agentpool-rs/tree/main/crates/agentpool-mcp#one-server-for-all-clients)
  it goes on when the client that has started it is gone. Without it, the server ends with its client, and so do its scripts.
  They do not come back after a restart of the server.
- `running_prompts` lists the scripts with what they wait for, and those that ended in the last day with their ID. `run_script` with
  that `id` gives the result.
- The app shows those of `agentpool-mcp serve` under **Agents → Shared server**, with their open questions, and can cancel them.
- Cancelling the task ends the script, and so does `cancel_prompt` with `script`. Its prompts are cancelled too.
  Whoever only waits for it with its `id` can stop that without ending it.
- When the program ends, prompts it has not waited for are cancelled. The log names them.
- There is no limit for the time. A program can use 256 MB of memory and return 16 MB; more than 40 KB of a result is not shown,
  but `result(id)` in another script has all of it. The server keeps up to 200 ended scripts for a day, with a shared 64 MiB limit for source, results and traces.

## Examples

Fix, review, and again until the review is fine:

```js
const schema = { type: "object", properties: { ok: { type: "boolean" }, problems: { type: "string" } }, required: ["ok", "problems"] }
let work = await ask({ agent: "codex", prompt: args.task, worktree: true })
for (let round = 1; round <= 3; round++) {
  const { value } = await ask({ agent: "claude", cwd: work.worktree.folder, prompt: "Review the changes since the last commit.", schema })
  console.log("round", round, value)
  if (value.ok) return { folder: work.worktree.folder, rounds: round }
  work = await ask({ agent: "codex", session: work.session, prompt: `Fix these problems: ${value.problems}` })
}
return { folder: work.worktree?.folder, unfinished: true }
```

Review what somebody else's agent has done in this folder, when it is done:

```js
const done = await event("turn_ended", it => it.cwd === cwd && it.script !== script)
return (await ask({ agent: "codex", prompt: `Review the uncommitted changes. They were made for: ${done.text}` })).text
```

The same question about many files, four at a time, whatever fails:

```js
const files = [...args.files]
const found = {}
const work = async () => {
  for (let file; (file = files.shift()); ) {
    try {
      found[file] = (await ask({ agent: "gemini", prompt: `Which functions of ${file} lack tests?` })).text
    } catch (error) {
      found[file] = `failed: ${error.message}`
    }
  }
}
await Promise.all([work(), work(), work(), work()])
return found
```

Look now and then, for an hour at most, and tell the other scripts:

```js
const schema = { type: "object", properties: { done: { type: "boolean" }, result: { type: "string" } }, required: ["done"] }
const end = Date.now() + 60 * 60_000
let session
while (Date.now() < end) {
  const look = await ask({ agent: "gemini", session, prompt: "Is the CI of the last commit done? Look with `gh run list`.", schema })
  session = look.session
  if (look.value.done) {
    emit("ci_done", look.value)
    return look.value.result
  }
  await sleep(5 * 60_000)
}
return "not done after an hour"
```

Another script that waits for it:

```js
const ci = await event("ci_done", { timeout: 2 * 60 * 60_000 })
if (!ci) return "nothing in two hours"
return (await ask({ agent: "codex", prompt: `The CI says: ${ci.data.result}. Sum up what is next.` })).text
```
