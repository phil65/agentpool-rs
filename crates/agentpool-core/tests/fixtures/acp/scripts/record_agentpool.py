"""Record the ACP v2 wire traffic agentpool's server sends for a scripted turn.

Runs agentpool's real `AgentPoolACPAgent` (v2) against a v2 client over in-memory streams,
with a FunctionModel that calls agentpool's built-in tools (fsspec toolset + bash) on a
temporary workspace, and writes every JSON-RPC message the agent sends as JSONL
({"kind", "method", "payload"}, the format of claude-agent-acp's scenario snapshots).

Usage: <agentpool venv python> -I record_agentpool.py OUT.jsonl
"""

import asyncio
import json
from pathlib import Path
import sys
import tempfile
from typing import Any

from aclientp.schema import v2
from aclientp.v2.agent import AgentSideConnection
from aclientp.v2.client import Client, ClientSideConnection
import anyio
from anyio.abc import ByteReceiveStream, ByteSendStream
from exxec import LocalExecutionEnvironment
from pydantic_ai.models.function import AgentInfo, DeltaToolCall, FunctionModel

from agentpool import Agent, AgentPool, AgentsManifest
from agentpool.tool_impls.bash import create_bash_tool
from agentpool_config.storage import SQLStorageConfig, StorageConfig
from agentpool_server.acp_server.acp_agent import AgentPoolACPAgent
from agentpool_toolsets.fsspec_toolset.toolset import FSSpecTools

ROOT = "/workspace"  # Paths in the recording are rewritten to this


class Reader(ByteReceiveStream):
    def __init__(self, stream):
        self._stream = stream

    async def receive(self, max_bytes: int = 65536) -> bytes:
        try:
            return await self._stream.receive()
        except anyio.ClosedResourceError as exc:
            raise anyio.EndOfStream from exc

    async def aclose(self) -> None:
        await self._stream.aclose()


class Writer(ByteSendStream):
    def __init__(self, stream, tap: list[bytes] | None = None):
        self._stream = stream
        self._tap = tap

    async def send(self, item: bytes) -> None:
        if self._tap is not None:
            self._tap.append(item)
        await self._stream.send(item)

    async def aclose(self) -> None:
        await self._stream.aclose()


class Recorder(Client):
    def __init__(self) -> None:
        self.idle = asyncio.Event()

    async def session_update(self, params: v2.UpdateSessionNotification) -> None:
        if isinstance(params.update, v2.IdleStateSessionUpdate):
            self.idle.set()

    async def request_permission(self, params):
        return v2.RequestPermissionResponse(
            outcome=v2.SelectedPermissionOutcome(option_id=params.options[0].option_id)
        )


STEPS: list[list[tuple[str, dict[str, Any]]]] = [
    [("list_directory", {"path": "src"}), ("read", {"path": "src/lib.rs"})],
    [("grep", {"pattern": "fn answer", "path": "src"})],
    [
        (
            "edit",
            {
                "path": "src/lib.rs",
                "old_string": "41 + 1",
                "new_string": "42",
                "description": "Simplify the answer",
            },
        )
    ],
    [("bash", {"command": "cd src && grep -c fn lib.rs | head -1"})],
]


async def stream(messages, info: AgentInfo):
    step = (len(messages) - 1) // 2
    if step < len(STEPS):
        calls = {
            i: DeltaToolCall(name=name, json_args=json.dumps(args), tool_call_id=f"call_{step}_{i}")
            for i, (name, args) in enumerate(STEPS[step])
        }
        yield calls
    else:
        yield "Done."


async def main(out: Path) -> None:
    tap: list[bytes] = []
    with tempfile.TemporaryDirectory() as tmp:
        (Path(tmp) / "src").mkdir()
        (Path(tmp) / "src" / "lib.rs").write_text(
            "pub fn answer() -> u32 {\n    41 + 1\n}\n\nfn main() {}\n"
        )
        env = LocalExecutionEnvironment(default_command_timeout=None, cwd=tmp)
        bash = create_bash_tool(env=env, requires_confirmation=True)
        fs_tools = FSSpecTools(env, cwd=tmp)
        storage = StorageConfig(providers=[SQLStorageConfig(url="sqlite+aiosqlite:///:memory:")])
        async with AgentPool(AgentsManifest(storage=storage)) as pool:
            agent = Agent(
                name="a",
                model=FunctionModel(stream_function=stream),
                tools=[bash],
                toolsets=[fs_tools],
                agent_pool=pool,
            )
            pool.register("a", agent)
            a_send, a_recv = anyio.create_memory_object_stream[bytes](1000)
            c_send, c_recv = anyio.create_memory_object_stream[bytes](1000)
            agent_conn = AgentSideConnection(
                lambda conn: AgentPoolACPAgent(conn, default_agent=agent),
                Writer(c_send, tap),
                Reader(a_recv),
            )
            recorder = Recorder()
            client_conn = ClientSideConnection(recorder, Writer(a_send), Reader(c_recv))
            await client_conn.initialize(
                v2.InitializeRequest(
                    protocol_version=2, info=v2.Implementation(name="agentpool-rs", version="0")
                )
            )
            session = await client_conn.new_session(v2.NewSessionRequest(cwd=tmp))
            await client_conn.prompt(
                v2.PromptRequest(
                    session_id=session.session_id,
                    prompt=[v2.TextContent(text="Look at src and simplify the answer")],
                )
            )
            await asyncio.wait_for(recorder.idle.wait(), 60)
            await asyncio.sleep(0.2)
            await client_conn.close()
            await agent_conn.close()
            sid = session.session_id

    lines = []
    for chunk in b"".join(tap).decode().splitlines():
        if not chunk.strip():
            continue
        msg = json.loads(chunk)
        if "method" in msg:
            kind = "request" if "id" in msg else "notification"
            entry = {"kind": kind, "method": msg["method"], "payload": msg.get("params")}
        else:
            entry = {"kind": "response", "method": None, "payload": msg.get("result", msg.get("error"))}
        text = json.dumps(entry, sort_keys=True, ensure_ascii=False)
        text = text.replace(tmp, ROOT).replace(sid, "<session>")
        lines.append(text)
    out.write_text("\n".join(lines) + "\n")


if __name__ == "__main__":
    asyncio.run(main(Path(sys.argv[1])))
