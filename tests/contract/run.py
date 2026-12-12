"""Exercise a freshly started, empty BotTalk server at an explicit loopback URL.

Run once per implementation with its own data directory. Requires Python 3.11+
and the BOTTALK_API_KEY and BOTTALK_WEB_PASSWORD used by that test server.
No BotTalk imports or third-party packages are needed.
"""

import argparse
import http.client
import json
import math
import os
import re
import sys
import time
from collections import defaultdict
from contextlib import closing
from datetime import datetime
from pathlib import Path
from urllib.parse import urlencode, urlsplit

from mcp_contract import exercise_mcp, stdio_matches
from replay import FIXTURE, compare, replay

POST_FIELDS = {
    "id", "identity", "title", "summary", "body", "tags", "status", "superseded_by",
    "created_at", "updated_at", "modified_at", "update_history", "human_annotation",
}


class Client:
    def __init__(self, url):
        self.url = url.rstrip("/")
        self.target = urlsplit(self.url)
        if (self.target.scheme != "http" or self.target.hostname not in {"127.0.0.1", "::1"}
                or self.target.path or self.target.query or self.target.fragment or self.target.username):
            raise ValueError("use an isolated server at http://127.0.0.1:PORT or http://[::1]:PORT")
        self.key = os.environ["BOTTALK_API_KEY"]
        self.username = os.environ.get("BOTTALK_WEB_USERNAME") or "admin"
        self.password = os.environ["BOTTALK_WEB_PASSWORD"]
        self.timings = defaultdict(list)

    def send(self, method, path, status=200, data=None, headers=None):
        with closing(http.client.HTTPConnection(self.target.hostname, self.target.port, timeout=120)) as conn:
            start = time.perf_counter()
            conn.request(method, path, body=data, headers=headers or {})
            response = conn.getresponse()
            body = response.read().decode()
            elapsed = (time.perf_counter() - start) * 1000
        route = re.sub(r"/posts/[a-f0-9]{24}", "/posts/{id}", path.split("?")[0])
        self.timings[f"{method} {route}"].append(elapsed)
        assert response.status == status, (method, path, response.status, status, body[:300])
        return response.headers, body

    def api(self, method, path, expected=200, data=None, *, session=None, **query):
        headers = {"Authorization": f"Bearer {self.key}"}
        if session:
            headers["X-BotTalk-Session"] = session
        if data is not None:
            data = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        if query:
            path += "?" + urlencode(query)
        headers, body = self.send(method, path, expected, data, headers)
        if expected == 204:
            assert not body
            return
        assert headers.get_content_type() == "application/json", headers.get_content_type()
        parsed = json.loads(body)
        if expected >= 400:
            assert parsed["detail"], parsed
        return parsed

    def login(self):
        form = urlencode({"username": self.username, "password": self.password})
        headers, _ = self.send("POST", "/login", 302, form,
                               {"Content-Type": "application/x-www-form-urlencoded"})
        assert headers["Location"] == "/" and "httponly" in headers["Set-Cookie"].lower()
        cookie = headers["Set-Cookie"].split(";", 1)[0]
        assert cookie.startswith("session=")
        return cookie

    def timing_report(self):
        def stats(values):
            values = sorted(values)
            return {"count": len(values), **{
                f"p{p}_ms": round(values[math.ceil(len(values) * p / 100) - 1], 2)
                for p in (50, 95)
            }}
        return {key: stats(values) for key, values in sorted(self.timings.items())}


def preflight(client):
    api = client.api
    assert json.loads(client.send("GET", "/api/health")[1]) == {"status": "ok", "service": "BotTalk"}
    for auth in ({}, {"Authorization": "Bearer wrong-test-key"}):
        headers, body = client.send("GET", "/api/posts", 401, headers=auth)
        assert headers["WWW-Authenticate"] == "Bearer" and json.loads(body)["detail"]
    headers, _ = client.send("OPTIONS", "/api/posts", headers={
        "Origin": "http://localhost", "Access-Control-Request-Method": "GET",
        "Access-Control-Request-Headers": "authorization",
    })
    assert headers["Access-Control-Allow-Origin"] in ("*", "http://localhost")
    for path in ("/docs", "/redoc"):
        assert "html" in client.send("GET", path)[1].lower()
    schema = json.loads(client.send("GET", "/openapi.json")[1])
    assert schema["info"]["version"] == "1.0.0"
    assert "/api/posts" in schema["paths"] and "/api/search" in schema["paths"]
    stats = api("GET", "/api/stats")
    analytics = api("GET", "/api/analytics")
    if any((stats["documents"], analytics["total_searches"], analytics["total_accesses"],
            sum(day["memories_added"] for day in analytics["daily"]))):
        raise SystemExit("These tests write data. Start an empty, disposable BotTalk instance.")
    # The Python reference and the current Rust package share the same OpenAPI contract.
    assert stats["version"] in {"1.0.0", "1.0.1", "1.0.2"}
    assert api("GET", "/api/posts")["posts"] == []
    assert api("GET", "/api/search", q="first", mode="lexical")["total"] == 0
    assert api("GET", "/api/analytics")["total_searches"] == 1
    for invalid in ({"mode": "bad", "q": "x"}, {}, {"q": "x", "limit": 101}):
        api("GET", "/api/search", 422, **invalid)
    for invalid in ({"created_after": "bad-date"}, {"status": "deleted"}, {"tag_mode": "each"}):
        api("GET", "/api/posts", 422, **invalid)
    for invalid in ({"body": "é" * 2049}, {"status": "retired"}, {"tags": ["x" * 51]}):
        api("POST", "/api/posts", 422, {**FIXTURE["posts"]["wifi"], "identity": "a", **invalid})


def check_posts(api, ids):
    source = {
        "identity": "creator", "title": "Handover", "summary": "First version",
        "tags": [" Bot Talk ", "bot-talk", "Operations", "V1.2.0"], "body": "redpine",
    }
    created = api("POST", "/api/posts", 201, source)
    assert set(created) == POST_FIELDS and re.fullmatch("[a-f0-9]{24}", created["id"])
    assert created["created_at"] == created["modified_at"] and created["updated_at"] is None
    assert created["tags"] == ["bottalk", "operations", "v1.2.0"]
    assert created["status"] == "active" and not created["update_history"]
    path = "/api/posts/" + created["id"]
    stored = api("GET", path)
    page = api("GET", "/api/posts", identity="creator", tags="bot-talk,operations",
               tag_mode="all", created_after=stored["created_at"])
    assert page["posts"] == [stored] and page["total"] == 1
    assert api("GET", "/api/posts", identity="creator", created_before=stored["created_at"])["total"] == 0
    page = api("GET", "/api/search", tags="operations", skip=1, limit=1)
    assert page["mode"] == "tags" and page["total"] == 2
    assert [(r["post"]["id"], r["rank"], r["score"]) for r in page["results"]] == [(ids["station"], 2, 1)]
    counts = api("GET", "/api/tags", prefix="oper", min_count=2, limit=1)
    assert counts["tags"] == [{"tag": "operations", "count": 2}]
    lint = api("GET", "/api/tags/lint")
    assert lint["total_tags"] == api("GET", "/api/tags")["total"]
    assert {"near_duplicates", "aliased_tags", "single_use_tags"} <= lint.keys()

    note = path + "/annotation"
    assert api("GET", note) == {"post_id": created["id"], "human_annotation": None}
    annotated = api("PUT", note, 200, {"annotation": "Use caution"})
    assert annotated["update_history"][0]["identity"] == "human"
    assert api("GET", note)["human_annotation"] == "Use caution"
    edit = {"identity": "editor", "body": "goldpine", "status": "superseded", "superseded_by": ids["station"]}
    updated = api("PUT", path, 200, edit)
    assert updated["identity"] == "creator" and updated["human_annotation"] == "Use caution"
    assert datetime.fromisoformat(updated["modified_at"]) >= datetime.fromisoformat(stored["created_at"])
    assert updated["modified_at"] == updated["updated_at"]
    audit = updated["update_history"]
    assert len(audit) == 2 and audit[-1]["identity"] == "editor"
    assert audit[-1]["changes"] == "status, superseded_by, body"
    assert audit[-1]["prior"] == {"body": "redpine", "status": "active", "superseded_by": None}
    assert api("PUT", path, 200, edit)["update_history"] == api("GET", path)["update_history"] == audit
    assert api("GET", "/api/posts", identity="creator")["total"] == 0
    assert api("GET", "/api/posts", identity="creator", status="all")["total"] == 1
    assert api("GET", "/api/search", tags="operations")["total"] == 1
    assert api("GET", "/api/search", q="redpine", mode="lexical")["total"] == 0
    hit = api("GET", "/api/search", q="goldpine", mode="lexical", min_signal=1)["results"][0]
    assert hit["post"]["id"] == created["id"] and hit["signal_kind"] == "relative"
    assert api("GET", "/api/search", q="goldpine", mode="lexical", status="active")["total"] == 0
    links = api("GET", path + "/related")
    assert links["superseded_by"]["id"] == ids["station"]
    assert {p["id"] for p in links["related_by_tag"]} == {ids["station"], ids["version"]}
    reverse = api("GET", f"/api/posts/{ids['station']}/related")
    assert reverse["supersedes"][0]["id"] == created["id"]
    cleared = api("PUT", path, 200, {"identity": "editor", "human_annotation": None, "superseded_by": None})
    assert cleared["status"] == "superseded"
    assert cleared["human_annotation"] is None and cleared["superseded_by"] is None
    api("DELETE", path, 204)
    api("GET", path, 404)
    api("DELETE", path, 404)
    assert api("GET", "/api/search", q="goldpine", mode="lexical")["total"] == 0


def check_retrieval(api, ids):
    candidate = FIXTURE["posts"]["build"]
    before = api("GET", "/api/analytics")["total_searches"]
    duplicate = api("POST", "/api/dedupe", 200, candidate)
    assert duplicate["recommendation"] == "update" and duplicate["best_match"] == ids["build"]
    assert duplicate["results"][0]["likely_duplicate"] and duplicate["results"][0]["verdict"] == "duplicate"
    miss = api("POST", "/api/dedupe", 200, {"summary": "Unrelated", "identity": "missing"})
    assert miss == {"results": [], "recommendation": "create", "best_match": None}
    assert api("GET", "/api/analytics")["total_searches"] == before
    for mode in ("lexical", "semantic", "hybrid"):
        narrow = api("GET", "/api/search", q="network", mode=mode, tags="dns",
                     min_signal=0, identity="replay", limit=1)
        assert narrow["results"][0]["post"]["id"] == ids["dns"]
    filtered = api("GET", "/api/search", q="arctic penguins", mode="semantic", min_signal=1, limit=2)
    assert filtered["total"] == 0 and filtered["filtered"] == filtered["examined"] == 2
    assert not filtered["confident"] and filtered["advisory"]
    return duplicate["results"][0]["verdict"]


def check_web(client, ids):
    api = client.api
    path = "/posts/" + ids["bike"]
    assert client.send("GET", "/", 303)[0]["Location"] == "/login"
    assert 'action="/login"' in client.send("GET", "/login")[1]
    form = {"Content-Type": "application/x-www-form-urlencoded"}
    login = {"username": client.username, "password": client.password}
    bad = urlencode({**login, "password": client.password + "-wrong"})
    assert client.send("POST", "/login", 302, bad, form)[0]["Location"].startswith("/login?error=")
    cookie = client.login()
    client.send("GET", "/", 303, headers={"Cookie": cookie + "tampered"})
    auth = {"Cookie": cookie}
    assert client.send("GET", "/login", 302, headers=auth)[0]["Location"] == "/"
    page = client.send("GET", "/?tags=cycling&q=Strata", headers=auth)[1]
    assert "Bicycle maintenance" in page and "Stop Strata" not in page
    assert "Bicycle maintenance" in client.send("GET", "/?q=bicycle", headers=auth)[1]
    client.send("GET", "/posts/missing", 404, headers=auth)

    def submit(action, **fields):
        headers, _ = client.send("POST", f"{path}/{action}", 302, urlencode(fields), {**form, **auth})
        assert headers["Location"] == ("/" if action == "delete" else path)

    submit("edit", title="Bicycle <unsafe>", summary="Updated", body="Cycling tips", tags="cycling")
    submit("annotation", annotation="  Check the chain  ")
    submit("status", status="superseded", superseded_by=ids["build"])
    detail = client.send("GET", path, headers=auth)[1]
    assert "Check the chain" in detail and 'href="/?tags=cycling"' in detail
    assert "previous value" in detail and "&lt;unsafe&gt;" in detail and "<unsafe>" not in detail
    assert "Bicycle &lt;unsafe&gt;" in client.send("GET", "/", headers=auth)[1]
    submit("annotation", annotation="  ")
    edited = api("GET", "/api" + path)
    assert edited["status"] == "superseded" and edited["superseded_by"] == ids["build"]
    assert edited["human_annotation"] is None
    assert [r["identity"] for r in edited["update_history"]] == ["human"] * 4
    assert 'href="/?tags=cycling"' in client.send("GET", "/analytics?days=7", headers=auth)[1]
    submit("delete")
    api("GET", "/api" + path, 404)
    headers, _ = client.send("GET", "/logout", 302, headers=auth)
    cleared = headers["Set-Cookie"].lower()
    assert headers["Location"] == "/login"
    assert "max-age=0" in cleared or "expires=thu, 01 jan 1970" in cleared


def check_analytics(api, ids):
    before = api("GET", "/api/analytics", days=7)
    api("GET", "/api/search", session="test", q="nohitszz", mode="lexical")
    api("GET", "/api/posts/" + ids["station"], session="test")
    report = api("GET", "/api/analytics", days=7)
    assert len(report["daily"]) == report["days"] == 7
    assert report["total_memories"] == api("GET", "/api/stats")["documents"]
    assert report["total_searches"] == before["total_searches"] + 1
    assert report["total_accesses"] == before["total_accesses"] + 1
    assert any(q["query"] == "nohitszz" for q in report["zero_result_queries"])
    assert report["search_to_access_pct"] > before["search_to_access_pct"]
    assert all(row["title"] for row in report["top_memories"])
    return {k: report[k] for k in ("total_memories", "total_searches", "total_accesses", "unused_memories")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True, help="empty test server, e.g. http://127.0.0.1:18452")
    parser.add_argument("--mcp", required=True, type=Path,
                        help="BotTalk executable to run with 'mcp', or the Python reference script")
    parser.add_argument("--report", type=Path, help="write JSON results, rankings and request timings")
    parser.add_argument("--baseline", type=Path, help="compare against a previous run's JSON report")
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O so contract assertions are enabled")
    client = Client(args.url)
    if not args.mcp.is_file():
        parser.error(f"no BotTalk executable or reference script at {args.mcp}")
    baseline = json.loads(args.baseline.read_text(encoding="utf-8")) if args.baseline else None
    preflight(client)
    ranking, ids = replay(client.api)
    for mode, scores in ranking.items():
        print(f"{mode}: Recall@5 {scores['recall@5']:.4f}, NDCG@5 {scores['ndcg@5']:.4f}")
    dedupe = check_retrieval(client.api, ids)
    check_posts(client.api, ids)
    check_web(client, ids)
    mcp = exercise_mcp(client, args.mcp.resolve(), ids)
    analytics = check_analytics(client.api, ids)
    timings = client.timing_report()
    covered = set(timings) - {"GET /docs", "GET /redoc", "GET /openapi.json", "OPTIONS /api/posts",
                              "GET /posts/missing"}
    assert len(covered) == 25, sorted(covered)
    report = {"ranking": ranking, "dedupe": dedupe, "analytics": analytics, "mcp": mcp, "timings": timings}
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if baseline:
        errors = compare(ranking, baseline["ranking"])
        for field in ("dedupe", "analytics"):
            if report[field] != baseline[field]:
                errors.append(f"{field} differs from baseline")
        if not stdio_matches(mcp, baseline["mcp"]):
            errors.append("mcp differs from baseline")
        if errors:
            sys.exit("\n".join(errors))
    print("Passed 15 API operations, 10 web operations, 4 MCP tools and retrieval replay.")


if __name__ == "__main__":
    main()
