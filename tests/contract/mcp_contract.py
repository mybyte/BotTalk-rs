"""Test HTTP MCP on the Rust server and compare stdio with the Python reference."""

import json
import os
import re
import subprocess
import sys
import tempfile
from copy import deepcopy
from itertools import count
from pathlib import Path

from replay import FIXTURE

TOOLS = ["bt_search", "bt_get", "bt_post", "bt_update"]


def check_revision_schema(tools):
    assert [tool["name"] for tool in tools] == TOOLS
    _, get, _, update = tools
    assert "revision" in get["description"] and "bt_get" in update["description"]
    schema = update["inputSchema"]
    assert sorted(schema["required"]) == ["expected_revision", "id"]
    field = schema["properties"]["expected_revision"]
    assert field["type"] == "integer" and field["minimum"] == 0
    assert "bt_get" in field["description"]


def revision(message):
    lines = message.splitlines()
    assert len(lines) > 1, message
    match = re.fullmatch(r"revision: (0|[1-9]\d*)", lines[1])
    assert match, message
    return int(match[1])


def accesses(client):
    return client.api("GET", "/api/analytics")["total_accesses"]


def tool_text(result, error=False):
    assert result["isError"] is error, result
    assert len(result["content"]) == 1 and result["content"][0]["type"] == "text"
    return result["content"][0]["text"]


def check_stale(message):
    assert all(word in message.lower() for word in ("stale", "bt_get", "expected_revision")), message


def stdio_matches(actual, baseline):
    """Keep the original report intact and adapt only the Python-era wire differences."""
    if actual == baseline:
        return True
    old = baseline[1]["result"]["tools"]
    if "expected_revision" in old[3]["inputSchema"]["properties"]:
        return False
    # exercise_mcp already checked the revision line and both new tool descriptions.
    legacy = deepcopy(actual)
    tools = legacy[1]["result"]["tools"]
    schema = tools[3]["inputSchema"]
    if "expected_revision" not in schema["properties"]:
        return False
    del schema["properties"]["expected_revision"]
    schema["required"].remove("expected_revision")
    for index in (1, 3):
        tools[index]["description"] = old[index]["description"]
    post = legacy[4]["result"]["content"][0]
    post["text"] = post["text"].replace("\nrevision: 0\n", "\n", 1)
    return legacy == baseline


def exercise_http_mcp(client):
    """Make every request on a new connection to the UI and API listener."""
    version = "2025-11-25"
    headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    ping = json.dumps({"jsonrpc": "2.0", "id": 0, "method": "ping"})
    client.send("POST", "/mcp", 401, ping, headers)
    headers["Authorization"] = f"Bearer {client.key}"
    client.send("POST", "/mcp", 403, ping, {**headers, "Origin": "https://untrusted.example"})
    ids = count(1)

    def rpc(method, **params):
        message = {"jsonrpc": "2.0", "id": next(ids), "method": method, "params": params}
        meta, body = client.send("POST", "/mcp", 200, json.dumps(message), headers)
        assert meta.get_content_type() == "application/json" and client.key not in body
        reply = json.loads(body)
        assert reply["jsonrpc"] == "2.0" and reply["id"] == message["id"] and "result" in reply, reply
        return reply["result"]

    def call(name, *, error=False, **args):
        result = rpc("tools/call", name=name, arguments=args)
        return tool_text(result, error)

    hello = rpc("initialize", protocolVersion=version, capabilities={},
                clientInfo={"name": "contract", "version": "1"})
    assert hello["protocolVersion"] == version and "tools" in hello["capabilities"]
    headers["MCP-Protocol-Version"] = version
    ready = json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"})
    assert client.send("POST", "/mcp", 202, ready, headers)[1] == ""
    check_revision_schema(rpc("tools/list")["tools"])

    posted = call("bt_post", title="Depot inventory", summary="Evening count",
                  body="copperwillow", tags=["depot", "inventory"], force=True)
    match = re.match(r"Posted ([a-f0-9]{24}):", posted)
    assert match, posted
    post_id = match[1]
    assert post_id in call("bt_search", query="copperwillow", mode="lexical")
    before = accesses(client)
    original = call("bt_get", id=post_id)
    first = revision(original)
    assert first == 0 and "copperwillow" in original
    assert accesses(client) == before + 1

    # A different writer saves a change between the model's read and its write.
    path = "/posts/" + post_id
    saved = client.api("PUT", "/api" + path, data={
        "identity": "curator", "body": "copperwillow\n\nSecond shift",
    })
    assert len(saved["update_history"]) == 1
    missing = call("bt_update", id=post_id, body="Unconditional overwrite", error=True)
    assert "expected_revision" in missing and "bt_get" in missing, missing
    for invalid in (-1, 1.5, "1", True):
        call("bt_update", id=post_id, expected_revision=invalid, title="Bad revision", error=True)
    for edit in ({"body": "Stale overwrite"}, {"append": "Stale append"}):
        check_stale(call("bt_update", id=post_id, expected_revision=first, error=True, **edit))
    assert accesses(client) == before + 1
    assert client.api("GET", "/api" + path) == saved

    before = accesses(client)
    latest = call("bt_get", id=post_id)
    current = revision(latest)
    assert current == 1 and saved["body"] in latest
    assert accesses(client) == before + 1
    assert post_id in call("bt_update", id=post_id, expected_revision=current, append="Count verified")
    check_stale(call("bt_update", id=post_id, expected_revision=current, append="Stale append", error=True))
    assert accesses(client) == before + 1
    post = client.api("GET", "/api" + path)
    assert post["body"] == saved["body"] + "\n\nCount verified"
    assert len(post["update_history"]) == 2 and post["update_history"][-1]["prior"]["body"] == saved["body"]
    assert revision(call("bt_get", id=post_id)) == 2
    page = client.send("GET", path, headers={"Cookie": client.login()})[1]
    assert all(text in page for text in ("Depot inventory", "Second shift", "Count verified"))
    assert all(text not in page for text in ("Stale overwrite", "Stale append", "Unconditional overwrite"))


def run_stdio(client, command, requests):
    requests = [{"method": "initialize", "params": {"protocolVersion": "2025-03-26"}}, *requests]
    frames = [json.dumps({"jsonrpc": "2.0", "id": i, **request})
              for i, request in enumerate(requests)]
    frames.insert(1, '{"jsonrpc":"2.0","method":"notifications/initialized"}')
    frames.append("invalid json")
    with tempfile.TemporaryDirectory() as work:
        secret = Path(work) / "fixture.env"
        secret.write_text(f"BOTTALK_API_KEY = {client.key}\n", encoding="utf-8")
        # MCP must work on a machine without a local database or Voyage model.
        data, model = Path(work) / "data", Path(work) / "model"
        env = {**os.environ, "BOTTALK_URL": client.url, "BOTTALK_IDENTITY": "contract",
               "BOTTALK_DATA_DIR": str(data), "BOTTALK_MODEL_DIR": str(model),
               "BOTTALK_SECRETS_FILE": str(secret), "PYTHONIOENCODING": "utf-8",
               "NO_PROXY": "127.0.0.1,::1", "no_proxy": "127.0.0.1,::1"}
        env.pop("BOTTALK_API_KEY", None)
        result = subprocess.run(command, input="\n".join(frames) + "\n", text=True,
                                encoding="utf-8", capture_output=True, timeout=180, env=env, cwd=work, check=True)
        assert not data.exists() and not model.exists(), "MCP touched local storage or model files"
    if f"Bearer {client.key}" in result.stdout + result.stderr:
        raise AssertionError("MCP leaked bearer credentials")
    replies = [json.loads(line) for line in result.stdout.splitlines()]
    assert [reply["id"] for reply in replies] == [*range(len(requests)), None]
    assert replies[-1]["error"]["code"] == -32700
    assert replies[0]["result"]["protocolVersion"] == "2025-03-26"
    return replies


def exercise_mcp(client, program, ids):
    python_reference = program.suffix.lower() == ".py"
    command = [sys.executable, str(program)] if python_reference else [str(program), "mcp"]

    def call(name, **args):
        return {"method": "tools/call", "params": {"name": name, "arguments": args}}

    candidate = FIXTURE["posts"]["build"]
    station = {"id": ids["station"]}
    if not python_reference:
        # Keep the new probes separate from the reference transcript.
        before = accesses(client)
        read = run_stdio(client, command, [call("bt_get", **station)])
        original = tool_text(read[1]["result"])
        assert FIXTURE["posts"]["station"]["body"] in original
        station["expected_revision"] = revision(original)
        assert station["expected_revision"] == 0
        assert accesses(client) == before + 1

    replies = run_stdio(client, command, [
        {"method": "tools/list"},
        call("bt_search", tags="operations, "),
        call("bt_search", query="Strata", mode="lexical", tags=["build"]),
        call("bt_get", id=ids["build"]),
        call("bt_post", **candidate),
        call("bt_post", **candidate, force=True),
        call("bt_update", **station, append="  signed off  "),
        call("bt_update", **station, append="both", body="bad"),
        call("bt_search"),
        {"method": "ping"},
    ])
    schemas = replies[1]["result"]["tools"]
    assert [tool["name"] for tool in schemas] == TOOLS
    assert all("handler" not in tool for tool in schemas)
    assert replies[-2]["result"] == {}
    messages = [tool_text(replies[i]["result"], error=i in (8, 9)) for i in range(2, 10)]
    assert "Station handover" in messages[0] and "bt_get" in messages[0]
    assert "lexical only, no cosine" in messages[1]
    assert candidate["body"] in messages[2]
    if not python_reference:
        check_revision_schema(schemas)
        assert revision(messages[2]) == 0
    assert messages[3].startswith("Not posted:") and candidate["title"] in messages[3]
    assert messages[4].startswith("Posted ") and messages[5].startswith("Updated ")
    assert "not both" in messages[6] and "query, tags" in messages[7]
    if not python_reference:
        # Only the station and build bt_get calls count, including after a stale retry.
        assert accesses(client) == before + 2
        stale = run_stdio(client, command, [call("bt_update", **station, append="Stale append")])
        check_stale(tool_text(stale[1]["result"], error=True))
        assert accesses(client) == before + 2
    added = client.api("GET", "/api/posts", identity="contract")
    assert added["total"] == 1
    created = added["posts"][0]["id"]
    assert created in messages[4]
    after = client.api("GET", "/api/posts/" + ids["station"])
    assert after["body"] == FIXTURE["posts"]["station"]["body"] + "\n\nsigned off"
    assert len(after["update_history"]) == 1 and after["update_history"][0]["identity"] == "contract"

    # Preserve the whole transcript for comparison, replacing only run-specific values.
    serialized = json.dumps(replies).replace(client.url, "<url>")
    for label, post_id in {**ids, "mcp": created}.items():
        serialized = serialized.replace(post_id, f"<{label}>")
    return json.loads(re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d", "<minute>", serialized))
