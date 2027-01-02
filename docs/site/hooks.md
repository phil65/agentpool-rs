# Hooks

A hook is a jq filter that sees every message between client and agents, and what happens when it
fires. A hook can run a command, change, answer or refuse the message, or cancel the turn. Hooks work
for all agents in the app, `agentpool-mcp` and `agentpool-mcp serve`. The two servers can also run
[saved programs](#saved-programs).

A hook on `session/prompt` is too late to change the agent, system prompt or MCP servers.
Use a [prompt program](scripts.md#prompt-programs) to change an `ask_agent` request before the server opens the session.

The messages are those of [ACP v2](https://agentclientprotocol.com), in both directions, also for agents that
speak v1. There is no list of events: whatever is in a message can be the trigger.

They are in `hooks.json`, next to `agents.json` in the [settings folder](settings.md).
Edit the file, or have an agent do it with the [tools](#tools-for-agents) of `agentpool-mcp`. Changes count from
the next message on.

```json
[
  {
    "id": "no-force-push",
    "when": ".message.method == \"session/request_permission\" and (.tool.rawInput | tostring | test(\"push.*--force\"))",
    "run": "echo 'No force pushes.' >&2; exit 2",
    "wait": true
  }
]
```

In the app, **Agents → Hooks** shows them: what is wrong with one that is not used, and what came of the last runs with
the app's agents. There you can also turn a hook off or delete it.

## Fields

| Field | |
|---|---|
| `id` | a name for it |
| `when` | jq filter on the [input](#input). The hook fires if the first output is neither `false` nor `null`. That output is passed on as `match` |
| `set` | jq filter whose first output takes the place of the message |
| `run` | shell command (`sh`, on Windows `cmd`). It gets the input as JSON on stdin and runs in the session's folder |
| `program` | name of a [saved program](#saved-programs) in your scripts folder, without the file extension |
| `wait` | hold the message until the command or program ends and follow its [answer](#answers). Otherwise the message goes on at once |
| `timeout` | seconds before stopping the command or program. Defaults to 60 |
| `disabled` | `true`: keep it, but turned off |

A hook needs at least one of `set`, `run` and `program`. Choose at most one of `run` and `program`.
If the hook also has `set`, the command or program gets the changed message.

## Saved programs

For example, to check a permission request with a [script](scripts.md), put this hook in `hooks.json`.

```json
{
  "id": "check-edit",
  "when": ".message.method == \"session/request_permission\" and .tool.kind == \"edit\"",
  "program": "check-edit",
  "wait": true
}
```

Save the program in `scripts/check-edit.ts` beside `agents.json`.

```ts
export default function checkEdit({tool}) {
  if (tool.locations?.some(file => file.path.endsWith(".lock"))) {
    return {decision: "deny", reason: "Leave lock files alone."}
  }
}
```

The program gets the complete [input](#input) as its first argument and as `args`, even if it
declares `input` fields. Options use their defaults. Return an [answer](#answers) object directly.
The server looks up the program and any named children it starts in your own `scripts/` folder only.
A repo's `.agents/scripts/` cannot override them.

These programs have the same tools as `run_script`. Questions from agents they prompt are cancelled.
An agent they prompt can also trigger hooks, so narrow `when` to avoid calling the same hook again.
Use `running_prompts` to find a run, [`script_trace`](scripts.md#watching-a-script) to follow its calls and `cancel_prompt` with its script ID to stop it.
The desktop app shows program hooks but reports a failed hook if one fires on its own connections.

## Input

```json
{
  "from": "agent",
  "agent": { "id": "codex", "name": "Codex" },
  "session": { "id": "…", "cwd": "/home/me/project" },
  "message": { "jsonrpc": "2.0", "method": "session/update", "params": {} },
  "request": null,
  "tool": null,
  "text": null,
  "match": true
}
```

| Field | |
|---|---|
| `from` | who has sent it: `client` or `agent` |
| `agent` | as in `agents.json`. An agent without a profile has no `id` |
| `session` | null for messages that belong to none, such as `initialize` |
| `message` | the message itself. A request has `method` and `id`, a notification `method`, a response `id` |
| `request` | for a response: the request it answers |
| `tool` | for all about a tool call: the whole call as known so far. A message often has only what is new |
| `text` | when a turn ends: all the agent has said in it, else null. So `.text` alone is the end of a turn |
| `match` | not for `when`: what that gave |

`tool` and `text` are what the agent has said, also if a hook has changed that on its way to the client.

The past that an agent repeats when a session is opened again fires nothing.

A filter that fails on a message does not fire for it. Most fields are missing in most messages: `.a.b.c` is
null then, but `test` and the like fail on null, so check the `method` first or use `tostring`.

The filters have nearly all of jq 1.8, but for `env`, `input`, `debug`, `halt` and modules.

## Answers

With `wait`, a program returns a JSON object and a command gives its exit code or prints JSON on stdout.

| | |
|---|---|
| exit code 0, no JSON | go on |
| exit code 2 | refuse the request; stderr is the reason |
| `{"decision": "deny", "reason": "…"}` | the same |
| `{"decision": "allow"}` | allow what a permission question is about. Other messages go on |
| `{"message": {…}}` | pass on this message instead. It keeps its `id` |
| `{"result": {…}}` | answer the request with this; it does not go on |
| `{"cancel": true}` | cancel the turn. Also without `wait`, if the turn still runs |

- A permission is allowed or refused once, not for always. ACP has no place for the reason there: the agent
  only hears that it may not. Other requests get an error with the reason.
- What an agent does after a refusal is up to it: Claude Code goes on, Codex and Antigravity end the turn.
- Only requests can be answered. All messages can be held and changed.
- A program that returns no answer lets the message go on. A thrown error, another exit code or a timeout records a failure and also lets the message go on.
- A permission request that no hook has answered is allowed if the agent has
  [`"permissions": "allow"`](agents.md#permissions). So "all but this" is a hook that refuses this. If one has failed on the request, its
  filter included, or can't be used, or has changed it, you are asked instead: it could have been the one to refuse.

## Rules

- The hooks look at a message in the order of the file, and the next one sees what the one before has changed.
  The first that refuses, answers or cancels ends it.
- A held message holds the later ones of its session from the same side, nothing else.
- Cancelling a turn always works: it ends the hooks that hold its session. They can see
  `session/cancel`, but not hold it.
- Without `wait`, the runs of a hook in a session come one after the other.
- Commands and programs end with the connection to the agent. If the agent ends while a message is held, the message goes on as
  it was.
- Messages can have secrets, such as the headers of MCP servers. Commands and programs get them.
  Keep them out of script results, thrown errors and `console.log` because other server clients can see those.
- A hook with an error is left out, the others work. If the file is no JSON, those from before stay.

**An agent's own tools can only be stopped if it asks for permission first.** If it does not, they show up
when they already run. Set the agent's mode so that it asks, or use its own hooks.

## Tools for agents

`agentpool-mcp` has three:

| Tool | |
|---|---|
| `hooks` | which there are, what is wrong with them, and what came of the last runs in this server |
| `set_hook` | add, replace or remove one |
| `try_hook` | see what filters do with a message, or with the last messages of an agent (in memory, since the server runs). Shows the `program` for each match without running a program or command |

To write one, look at real messages first: `try_hook` with an `agent` and `"when": "."` shows the last ones.

## Examples

Refuse commands, whatever the agent's own rules are:

```json
{
  "id": "no-rm",
  "when": ".message.method == \"session/request_permission\" and (.tool.rawInput | tostring | test(\"rm -rf\"))",
  "run": "echo 'Move it to the trash instead.' >&2; exit 2",
  "wait": true
}
```

Allow reading without a question:

```json
{
  "id": "may-read",
  "when": ".message.method == \"session/request_permission\" and .tool.kind == \"read\"",
  "run": "echo '{\"decision\": \"allow\"}'",
  "wait": true
}
```

Say when an agent is done, with the start of its answer:

```json
{
  "id": "done",
  "when": ".text",
  "run": "jq -j '.agent.name, \"\\u0000\", .text[:200]' | xargs -0 notify-send"
}
```

Format what an agent has edited:

```json
{
  "id": "format",
  "when": ".message.params.update.status == \"completed\" and .tool.kind == \"edit\"",
  "run": "cargo fmt"
}
```

Keep a list of all commands:

```json
{
  "id": "commands",
  "when": "select(.message.params.update.status == \"completed\" and .tool.kind == \"execute\") | .tool.rawInput",
  "run": "jq -c '{agent: .agent.id, folder: .session.cwd, input: .match}' >> ~/agent-commands.jsonl"
}
```

Add something to each prompt:

```json
{
  "id": "short",
  "when": ".message.method == \"session/prompt\"",
  "set": ".message | .params.prompt += [{type: \"text\", text: \"Answer in at most five sentences.\"}]"
}
```

Send no keys to agents:

```json
{
  "id": "no-keys",
  "when": ".message.method == \"session/prompt\" and (.message.params.prompt | tostring | test(\"sk-[A-Za-z0-9_-]{20}\"))",
  "run": "echo 'There is a key in this prompt.' >&2; exit 2",
  "wait": true
}
```

Cancel the turn when an agent touches what it should not:

```json
{
  "id": "migrations",
  "when": ".message.params.update.toolCallId and any(.tool.locations[]?.path; test(\"/migrations/\"))",
  "run": "echo '{\"cancel\": true}'"
}
```

Only for some agents, sessions or folders: `.agent.id == "codex"` or
`(.session.cwd | tostring | startswith("/home/me/work"))` with `and` in front of the rest.
