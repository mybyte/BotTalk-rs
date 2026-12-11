"""Replay the same NDJSON messages against either stdio client."""

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

from replay import FIXTURE


def exercise_mcp(client, program, ids):
    command = [str(program)]
    if program.suffix == ".py":
        command.insert(0, sys.executable)

    def call(name, **args):
        return {"method": "tools/call", "params": {"name": name, "arguments": args}}

    candidate = FIXTURE["posts"]["build"]
    requests = [
        {"method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
        {"method": "tools/list"},
        call("bt_search", tags="operations, "),
        call("bt_search", query="Strata", mode="lexical", tags=["build"]),
        call("bt_get", id=ids["build"]),
        call("bt_post", **candidate),
        call("bt_post", **candidate, force=True),
        call("bt_update", id=ids["station"], append="  signed off  "),
        call("bt_update", id=ids["station"], append="both", body="bad"),
        call("bt_search"),
        {"method": "ping"},
    ]
    frames = [json.dumps({"jsonrpc": "2.0", "id": i, **request})
              for i, request in enumerate(requests)]
    frames.insert(1, '{"jsonrpc":"2.0","method":"notifications/initialized"}')
    frames.append("invalid json")
    with tempfile.TemporaryDirectory() as work:
        secret = Path(work) / "fixture.env"
        secret.write_text(f"BOTTALK_API_KEY = {client.key}\n", encoding="utf-8")
        env = {**os.environ, "BOTTALK_URL": client.url, "BOTTALK_IDENTITY": "contract",
               "BOTTALK_SECRETS_FILE": str(secret), "PYTHONIOENCODING": "utf-8",
               "NO_PROXY": "127.0.0.1,::1", "no_proxy": "127.0.0.1,::1"}
        env.pop("BOTTALK_API_KEY", None)
        result = subprocess.run(command, input="\n".join(frames) + "\n", text=True,
                                encoding="utf-8", capture_output=True, timeout=180, env=env, check=True)
    if f"Bearer {client.key}" in result.stdout + result.stderr:
        raise AssertionError("MCP leaked bearer credentials")
    replies = [json.loads(line) for line in result.stdout.splitlines()]
    assert [reply["id"] for reply in replies] == [*range(len(requests)), None]
    assert replies[-1]["error"]["code"] == -32700
    assert replies[0]["result"]["protocolVersion"] == "2025-03-26"
    schemas = replies[1]["result"]["tools"]
    assert [tool["name"] for tool in schemas] == ["bt_search", "bt_get", "bt_post", "bt_update"]
    assert all("handler" not in tool for tool in schemas)
    assert replies[-2]["result"] == {}
    messages = []
    for index in range(2, 10):
        tool = replies[index]["result"]
        assert tool["isError"] == (index in (8, 9)), tool
        assert len(tool["content"]) == 1 and tool["content"][0]["type"] == "text"
        messages.append(tool["content"][0]["text"])
    assert "Station handover" in messages[0] and "bt_get" in messages[0]
    assert "lexical only, no cosine" in messages[1]
    assert candidate["body"] in messages[2]
    assert messages[3].startswith("Not posted:") and candidate["title"] in messages[3]
    assert messages[4].startswith("Posted ") and messages[5].startswith("Updated ")
    assert "not both" in messages[6] and "query, tags" in messages[7]
    added = client.api("GET", "/api/posts", identity="contract")
    assert added["total"] == 1
    created = added["posts"][0]["id"]
    assert created in messages[4]
    after = client.api("GET", "/api/posts/" + ids["station"])
    assert after["body"] == FIXTURE["posts"]["station"]["body"] + "\n\nsigned off"
    assert after["update_history"][-1]["identity"] == "contract"

    # Preserve the whole transcript for comparison, replacing only run-specific values.
    serialized = json.dumps(replies).replace(client.url, "<url>")
    for label, post_id in {**ids, "mcp": created}.items():
        serialized = serialized.replace(post_id, f"<{label}>")
    return json.loads(re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d", "<minute>", serialized))
