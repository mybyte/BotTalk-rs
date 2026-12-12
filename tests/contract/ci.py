"""Run release acceptance with an isolated server, model and test credentials."""

import argparse
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from mcp_contract import exercise_http_mcp
from run import Client

SUITE = Path(__file__).resolve().with_name("run.py")


def command(server, *args, timeout=120):
    subprocess.run([server, *args], check=True, timeout=timeout)


@contextmanager
def serve(server, data):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    os.environ.update(BOTTALK_PORT=str(port), BOTTALK_DATA_DIR=str(data))
    process = subprocess.Popen([server, "serve"])
    try:
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise RuntimeError(f"server exited during startup with {process.returncode}")
            probe = subprocess.run([server, "healthcheck"], capture_output=True, timeout=10)
            if probe.returncode == 0:
                break
            time.sleep(0.25)
        else:
            raise TimeoutError("BotTalk did not become ready")
        yield Client(f"http://127.0.0.1:{port}")
        if process.poll() is not None:
            raise RuntimeError(f"server exited during tests with {process.returncode}")
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=45)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise
            # TerminateProcess on Windows exercises crash recovery. Linux
            # delivers SIGTERM and must finish draining requests successfully.
            if os.name == "posix" and process.returncode:
                raise RuntimeError(f"server shutdown failed with {process.returncode}")


def snapshot(client):
    page = client.api("GET", "/api/posts", status="all", limit=100)
    assert page["total"] == len(page["posts"]) > 0
    assert any(p["body"].endswith("signed off") and p["update_history"] for p in page["posts"])
    stats = client.api("GET", "/api/analytics", days=30)
    return page, stats["total_searches"], stats["total_accesses"]


def acceptance(server, model_dir, work):
    data, backup, restored = work / "live", work / "backup", work / "restored"
    report = work / "contract.json"
    os.environ.update(
        BOTTALK_API_KEY=secrets.token_hex(24),
        BOTTALK_WEB_USERNAME="contract",
        BOTTALK_WEB_PASSWORD=secrets.token_hex(24),
        BOTTALK_SECRET_KEY=secrets.token_hex(32),
        BOTTALK_HOST="127.0.0.1",
        BOTTALK_URL="http://127.0.0.1:0",  # The HTTP MCP server must not call a configured stdio backend.
        BOTTALK_DATA_DIR=str(data),
        BOTTALK_MODEL_DIR=str(model_dir),
    )
    command(server, "fetch-model", timeout=1800)
    command(server, "init")
    with serve(server, data) as client:
        subprocess.run(
            [sys.executable, "-B", SUITE, "--url", client.url, "--mcp", server, "--report", report,
             "--baseline", SUITE.with_name("reference.json")],
            check=True, timeout=900,
        )
        expected = snapshot(client)
        # All eight answerable examples score 1.0 in the reference implementation.
        for mode, scores in json.loads(report.read_text(encoding="utf-8"))["ranking"].items():
            assert scores["recall@5"] == scores["ndcg@5"] == 1, f"{mode} replay regressed"
    command(server, "verify")
    command(server, "backup", backup)
    command(server, "--data-dir", restored, "restore", backup)
    command(server, "--data-dir", restored, "reindex")
    command(server, "--data-dir", restored, "reembed", timeout=600)
    command(server, "--data-dir", restored, "verify")
    for directory in (data, restored):
        with serve(server, directory) as client:
            assert snapshot(client) == expected, f"{directory.name} lost posts, edits or events"
            search = client.api("GET", "/api/search", q="amberwillow", min_signal=0)
            assert any(row["post"]["title"] == "Station handover" for row in search["results"])
            if directory == restored:
                exercise_http_mcp(client)
                print("Verified four HTTP MCP tools, REST and web UI on one port.")
    print("Verified recovery after restart and restore.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=Path, help="BotTalk executable for serve and mcp")
    parser.add_argument("--model-dir", type=Path, help="Reuse a verified model directory")
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O so contract assertions are enabled")
    server = args.server.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="bottalk-ci-") as root:
        work = Path(root).resolve()
        model_dir = args.model_dir.resolve() if args.model_dir else work / "models"
        previous = Path.cwd()
        try:
            # Keep the caller's .env out of this fresh installation.
            os.chdir(work)
            acceptance(server, model_dir, work)
        finally:
            os.chdir(previous)


if __name__ == "__main__":
    main()
