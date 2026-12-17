"""Convert codex-acp v2 test fixtures (JSON arrays) to the JSONL wire format.

Each input is one of codex-acp's `src/__tests__/CodexACPAgent/data/*-v2-*.json` files:
- an array of bare `update` objects (sent to session `thread-1`),
- an array of `{"sessionId", "update"}` notifications,
- an array of `{"sessionUpdate": update}` / `{"permissionRequest": params}` records.

Test-only keys the codex tests add for readability (`decoded`, `decodedOutput`) are dropped.
Usage: codex_to_jsonl.py IN.json OUT.jsonl
"""

import json
import sys

SESSION = "thread-1"
TEST_ONLY = {"decoded", "decodedOutput"}


def note(update):
    return {
        "kind": "notification",
        "method": "session/update",
        "payload": {"sessionId": SESSION, "update": update},
    }


def clean(update):
    return {k: v for k, v in update.items() if k not in TEST_ONLY}


def convert(item):
    if "permissionRequest" in item:
        return {"kind": "request", "method": "session/request_permission", "payload": item["permissionRequest"]}
    if "sessionUpdate" in item and isinstance(item["sessionUpdate"], dict):
        return note(clean(item["sessionUpdate"]))
    if "update" in item and "sessionId" in item:
        return {
            "kind": "notification",
            "method": "session/update",
            "payload": {"sessionId": item["sessionId"], "update": clean(item["update"])},
        }
    if "sessionUpdate" in item:
        return note(clean(item))
    raise ValueError(f"unknown record: {item}")


src, dst = sys.argv[1:3]
records = [convert(item) for item in json.load(open(src))]
with open(dst, "w") as out:
    for r in records:
        out.write(json.dumps(r, sort_keys=True, ensure_ascii=False) + "\n")
