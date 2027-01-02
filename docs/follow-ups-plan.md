# Prompts to an agent that is working

Status: built and in 0.12.0 (2026-12-30): `Agent::steer` and `Agent::queue` in `agentpool-service/src/agent.rs`, `steer` in
`agentpool-core/src/services/agent/client/mod.rs`. Tried with the real agents, each told to sleep five times and say RED, then after
14 s to stop and say BLUE: Codex and Claude Code did so within 3 to 4 s; Antigravity has only `queue`.

Open, seen in that trial: a client that can't ask anyone refuses what an agent needs permission for, and if the agent says nothing
after that, the answer is empty and no error. It should say what was refused, and that nobody could be asked.

An agent that asks another one often learns something while that one works: "leave the good ones alone", "the other
branch has changed that file". Today `ask_agent` answers `Session … is still busy with another prompt`, so the only way is to
cancel, wait, and ask again in the same session.

## What ACP has

The RFD [prompt delivery](https://github.com/agentclientprotocol/agent-client-protocol/pull/1261) (open, last changed 2026-12-08) says
what we need in one field of `session/prompt`, with a capability `session.prompt.delivery` for each value:

- `delivery: "steer"`: into the running turn, at its next safe point;
- `delivery: "queue"`: held until the turn ends, then a turn of its own.

v2 as it is lets a client prompt during a turn, but leaves it to the agent whether that steers or waits
([prompts during active work](https://agentclientprotocol.com/protocol/v2/prompt-lifecycle#prompts-during-active-work)). The response means "inserted", `$/cancel_request` takes back what still waits. The schema crate (1.26.1) and the agents don't have it yet;
aclientp has the types. What agents do today (asked with `initialize`, and read in their code, 2026-12-30):

| Agent | Into the running turn |
| --- | --- |
| codex-acp 2.18, v1 and v2 | `_session/steering`, told by `_meta.steering.supported`. A plain v2 prompt steers, too, but waits for the next turn when it can't |
| claude-agent-acp 0.120, v1 | `_session/steering`, the same |
| claude-agent-acp 0.120, v2 | a plain `session/prompt` steers; no `_meta.steering`, no explicit way |
| Antigravity (`agy acp` 1.6, v1) | nothing told: only after the turn |

`_session/steering` with `_meta: {steering: {idleBehavior: "promptRequired"}}` answers `injected`, or `promptRequired` if no turn runs. So
nobody starts a turn by mistake when the old one has just ended.

## The tool

No new tool: `ask_agent` with a `session` is the follow-up already. It gets the field of ACP, by the same name and with the same values:

```
ask_agent {agent, session, prompt, cwd, delivery: "steer" | "queue"}
```

- **`steer`** returns at once: `{session, delivered: "steered"}`. The answer comes with the call that runs, for it is one turn. The result says so.
- **`queue`** waits for the end of the turn, then runs as a turn of its own and gives its own answer, as a task like every other. We hold it
  ourselves, so it works with every agent, and cancelling the call takes it back. Several wait in order. If the turn before fails or is cancelled the next one still runs:
  who doesn't want that cancels it.
- **Without `delivery`** a busy session stays an error, and the error names both values. The caller has to say what it means: a default would sometimes be the wrong
  one, and nobody would notice.
- **Nothing runs**: both are an ordinary prompt with an ordinary answer.
- **An agent that can't be steered**: an error that says so and names `queue`, and cancel and go on. It is never queued quietly instead.
- `options`, `meta`, `schema` and `worktree` together with `steer` are errors: they belong to a turn. With `queue` they count when its turn begins.
- A steered prompt of another caller is allowed, as `cancel_prompt` is: all share one server.

## Below it

- **core**: one function, `steer(session, blocks) -> Injected | NoTurn | Unsupported`, which picks by what the agent tells, in this order: `session.prompt.delivery.steer` (as soon as the schema has it),
  `_meta.steering.supported`, a plain prompt for Claude in v2 (by its name and version, the only such case; goes when it tells `delivery`). The rest of agentpool only knows the words of ACP.
- **The app** needs nothing: its *Send now* sends a plain prompt during the turn, which steers Codex and Claude in v2.
- **Hooks** see it as a message from the client as all others.
- **`run_script`**: `delivery` in `ask`.
- **`running_prompts`** shows what waits in a queue, and what was steered in: the first words of each, with the time.
- **A steer that comes too late**: with Claude in v2 it may begin a turn of its own. A steer belongs to the turn it was sent into, so that is
  not over before the agent has said what came of each of them, and for two seconds more in case it goes on. No other prompt, reminder or
  clean-up of a worktree gets in between, and nobody has to find out which turn an answer is from.

## The other way round

An agent that has a question for whoever asked it, not for the user ("may I change this shared file?"). MCP tasks have the form for it, `input_required` answered with `tasks/update`,
but clients show such questions to the person. Until a client gives them to its model, the way is: the agent ends its turn with the question, and the caller goes on in the session. Not part of this.

## Steps

1. fake agent: `_session/steering` (injected, promptRequired), and one that can't; core `steer` with tests.
2. `ask_agent.delivery`, the queue, texts of errors, `running_prompts`; tests: steer into a turn, steer after its end, queue order, cancel of a waiting one, each wrong combination.
3. Once with each real agent: say something in the middle of a long turn, and see in its answer that it was heard.
4. The app's queue, `run_script`, docs page, acp-v2-status.md.
5. Release 0.12.0. Watch the RFD; when it is in, `delivery` goes over the wire as it is.
