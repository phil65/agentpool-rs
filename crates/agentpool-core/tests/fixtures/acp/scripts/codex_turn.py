"""Build codex-acp/turn-explore-edit-run.jsonl: one turn of the shapes codex-acp sends.

Records copied from codex-acp's v2 fixtures keep their shape (ids renamed per call); the
search and list-files calls have no upstream fixture and are built from
`src/tool-calls/reporters/CommandReporter.ts` (`commandActionFacts`, `searchTitle`) and the
completion shape of `terminal-v2-no-terminal.json`; those lines carry an `origin` key.
Usage: codex_turn.py OUT.jsonl
"""

import base64
import json
import sys

SID = "thread-1"
DERIVED = "derived from CommandReporter.ts commandActionFacts/searchTitle (codex-acp da127ef)"


def up(update, origin=None):
    rec = {"kind": "notification", "method": "session/update", "payload": {"sessionId": SID, "update": update}}
    if origin:
        rec["origin"] = origin
    return rec


def b64(text):
    return base64.b64encode(text.encode()).decode()


recs = [
    up({"sessionUpdate": "user_message", "messageId": "user-1", "content": [{"type": "text", "text": "Fix the TODOs in src"}]}),
    up({"sessionUpdate": "state_update", "state": "running", "background": []}),
    # read (terminal-v2-no-terminal.json)
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-read", "title": "Read file '/workspace/src/a.ts'", "kind": "read", "status": "in_progress", "locations": [{"path": "/workspace/src/a.ts"}]}),
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-read", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "export {};\n"}}], "rawOutput": {"exit_code": 0}}),
    # search, list files (no upstream fixture)
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-search", "title": "Search for 'TODO' in src", "kind": "search", "status": "in_progress"}, DERIVED),
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-search", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "src/a.ts:3:// TODO\n"}}], "rawOutput": {"exit_code": 0}}, DERIVED),
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-list", "title": "List files in 'src'", "kind": "read", "status": "in_progress"}, DERIVED),
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-list", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "a.ts\nb.ts\n"}}], "rawOutput": {"exit_code": 0}}, DERIVED),
    # file change (diff-v2-edit.json)
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-edit", "title": "Editing files", "kind": "edit", "status": "in_progress", "content": [{"type": "diff", "changes": [{"path": "/workspace/src/a.ts", "operation": "modify"}], "patch": {"format": "git_patch", "text": "diff --git /workspace/src/a.ts /workspace/src/a.ts\n--- /workspace/src/a.ts\n+++ /workspace/src/a.ts\n@@ -1,3 +1,3 @@\n export {};\n-// TODO\n+// done\n"}, "_meta": {"kind": "update"}}]}),
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-edit", "status": "completed"}),
    # a multi-action command: rawInput.command is Codex's item.command verbatim, title stripped
    # (terminal-v2-snapshot.json, with a command of several parsed actions)
    up({"sessionUpdate": "terminal_update", "terminalId": "item-shell", "command": "cd src && npm test -- --run | tail -5", "cwd": "/workspace"}),
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-shell", "title": "cd src && npm test -- --run | tail -5", "kind": "execute", "status": "in_progress", "content": [{"type": "terminal", "terminalId": "item-shell"}], "rawInput": {"command": "/bin/zsh -lc 'cd src && npm test -- --run | tail -5'", "cwd": "/workspace"}}),
    up({"sessionUpdate": "terminal_output_chunk", "terminalId": "item-shell", "data": b64("PASS a.test.ts\r\n")}),
    up({"sessionUpdate": "terminal_update", "terminalId": "item-shell", "exitStatus": {"exitCode": 0, "signal": None}}),
    up({"sessionUpdate": "tool_call_update", "toolCallId": "item-shell", "status": "completed"}),
    up({"sessionUpdate": "agent_message_chunk", "messageId": "msg-1", "content": {"type": "text", "text": "Fixed the TODO."}}),
    up({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "background": []}),
]

with open(sys.argv[1], "w") as out:
    for r in recs:
        out.write(json.dumps(r, sort_keys=True, ensure_ascii=False) + "\n")
