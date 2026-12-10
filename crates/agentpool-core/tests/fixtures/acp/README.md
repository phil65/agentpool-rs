# ACP v2 wire fixtures

Recorded ACP v2 traffic of real agents, replayed by
`src/services/agent/client/fixture_tests.rs` through the client's own conversion and routing
into an `AcpThread`, then projected into transcript rows (`thread::rows::project_rows`) with
the shell commands `shell::command_of` / `shell::permission_command` find.

Format: JSONL, one JSON-RPC message the agent sent per line,
`{"kind": "notification" | "request" | "response", "method", "payload"}` (the format of
claude-agent-acp's scenario snapshots). Only `session/update` notifications and
`session/request_permission` requests are replayed. A line may carry an `origin` key: it was
built from the adapter's code, not copied from a recording.

## `claude-agent-acp/`

[agentclientprotocol/claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp)
at `ab30ab98227ef607afdbd74f6269addeb534bf21` (2026-12-09), Apache-2.0. Copied unchanged from
`src/tests/acp-scenarios/__snapshots__/v2/<name>.jsonl`: the adapter's v2 output for scripted
Claude Code SDK streams (`src/tests/acp-scenarios/scenarios.ts`). Placeholders as upstream:
`<session>`, `<cwd>`, `<id-N>`. The shapes come from `src/tool-calls/reporters/*.ts` (titles,
kinds), `src/v2/tool-call.ts` (v1 report → v2 update), `src/v2/terminal.ts` (terminals) and
`src/v2/permissions.ts`.

## `codex-acp/`

[agentclientprotocol/codex-acp](https://github.com/agentclientprotocol/codex-acp) at
`da127ef1c7dcf1e3532b1ec68b4176e6dc6fdc7d` (2026-12-10), Apache-2.0.

- `<name>.jsonl`: converted from `src/__tests__/CodexACPAgent/data/<name with -v2>.json`
  (`scripts/codex_to_jsonl.py`: arrays of updates become `session/update` notifications to
  `thread-1`; the tests' `decoded` / `decodedOutput` keys are dropped).
- `turn-explore-edit-run.jsonl`: one turn assembled by `scripts/codex_turn.py`: the read,
  edit and terminal records of those fixtures, plus a search and a list-files call built from
  `src/tool-calls/reporters/CommandReporter.ts` (`commandActionFacts`, `searchTitle`; marked
  with `origin`). The shell call uses a command of several parsed actions, for which codex-acp
  sends Codex's `item.command` verbatim as `rawInput.command` (`/bin/zsh -lc '…'`) and the
  stripped command as the title and terminal command (`terminal-v2-snapshot.json`).

## `agentpool/`

[phil65/agentpool](https://github.com/phil65/agentpool) at `dfa1dc0fb` (2026-12-07).
`turn-explore-edit-run.jsonl` is recorded by `scripts/record_agentpool.py`: agentpool's
`AgentPoolACPAgent` (v2) with a pydantic-ai `FunctionModel` that calls the built-in
`list_directory`, `read`, `grep`, `edit` (fsspec toolset) and `bash` (with confirmation)
tools on a temporary workspace, rewritten to `/workspace`. Run it with agentpool's venv:
`~/dev/oss/agentpool/.venv/bin/python -I scripts/record_agentpool.py out.jsonl`.
