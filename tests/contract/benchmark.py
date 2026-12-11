"""Time a single client against an empty, disposable BotTalk loopback server.

Set BOTTALK_API_KEY and use a fresh data directory for each implementation.
Run with --url http://127.0.0.1:PORT --report reference.json, then repeat
on the other implementation with --report rust.json --baseline reference.json.
The benchmark leaves its synthetic posts and events in the test store.
"""

import argparse
import json
import os
import time
from pathlib import Path

from run import Client


def measure(client, operation, samples, warmup):
    """Nearest-rank HTTP latency through body receipt, wall-clock serial throughput."""
    for i in range(warmup):
        operation(i)
    client.timings.clear()
    start = time.perf_counter()
    for i in range(warmup, warmup + samples):
        operation(i)
    elapsed = time.perf_counter() - start
    (stats,) = client.timing_report().values()
    assert stats["count"] == samples
    return {**stats, "requests_per_second": round(samples / elapsed, 2)}


def seed(api, ids, size, history):
    for i in range(len(ids), size):
        post = api("POST", "/api/posts", 201, {
            "identity": f"worker-{i % 4}",
            "title": f"Station log {i}",
            "summary": f"Daily inspection and equipment checks for station {i}.",
            "tags": ["station-log", f"site-{i}"] + (["bench-focus"] if i == 0 else []),
            "body": "The handover phrase is amberwillow." if i == 0 else f"Pump {i} passed inspection.",
        })
        ids.append(post["id"])
        if i == 1:
            for revision in range(history):
                api("PUT", "/api/posts/" + post["id"], data={
                    "identity": "editor", "human_annotation": f"Inspection note {revision}",
                })


def workloads(api, ids, history):
    def hybrid(selective):
        filters = {"tags": "bench-focus"} if selective else {}
        result = api("GET", "/api/search", q="amberwillow", mode="hybrid",
                     limit=5, min_signal=0, **filters)
        hits = [hit["post"]["id"] for hit in result["results"]]
        assert ids[0] in hits and (not selective or hits == [ids[0]])

    def write(i):
        # A new target at each size holds corpus size fixed while forcing inference.
        body = f"Pump inspection record {i} confirmed after maintenance."
        result = api("PUT", "/api/posts/" + ids[-1], data={"identity": "editor", "body": body})
        assert result["body"] == body and len(result["update_history"]) == i + 1

    def read_history(_):
        assert len(api("GET", "/api/posts/" + ids[1])["update_history"]) == history

    def analytics(_):
        assert api("GET", "/api/analytics", days=30)["total_memories"] == len(ids)

    return {
        "hybrid": lambda _: hybrid(False),
        "hybrid_selective": lambda _: hybrid(True),
        "body_update": write,
        "history_read": read_history,
        "tag_lint": lambda _: api("GET", "/api/tags/lint"),
        "analytics": analytics,
    }


def benchmark(client, sizes, history, samples, warmup):
    api = client.api
    usage = api("GET", "/api/analytics", days=3650)
    if (api("GET", "/api/stats")["documents"] or usage["total_memories"]
            or usage["total_searches"] or usage["total_accesses"]
            or any(day["memories_added"] for day in usage["daily"])):
        raise SystemExit("Refusing to benchmark a populated store. Use a fresh test directory.")

    ids, results = [], {}
    for size in sizes:
        seed(api, ids, size, history)
        timings = {name: measure(client, op, samples, warmup)
                   for name, op in workloads(api, ids, history).items()}
        stats = api("GET", "/api/stats")
        assert stats["documents"] == size
        # Python reports only the main file. Rust reports the database directory.
        results[str(size)] = {"reported_database_bytes": stats["database_size_bytes"], "timings": timings}
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--sizes", type=int, nargs="+", default=[10, 30])
    parser.add_argument("--samples", type=int, default=20)
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--history", type=int, default=20)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    if not __debug__ or min(args.samples, args.warmup, args.history) < 1:
        parser.error("use positive counts and run without -O")
    if args.sizes[0] < 3 or args.sizes != sorted(set(args.sizes)):
        parser.error("sizes must be strictly increasing and start at 3 or more")
    settings = {key: vars(args)[key] for key in ("sizes", "samples", "warmup", "history")}
    baseline = json.loads(args.baseline.read_text(encoding="utf-8")) if args.baseline else None
    if baseline is not None and baseline["settings"] != settings:
        parser.error("use the same workload settings as the baseline")

    # The shared contract client also supports browser tests. This run uses only the API.
    if not os.environ.get("BOTTALK_API_KEY"):
        parser.error("set BOTTALK_API_KEY to match the local test server")
    os.environ.setdefault("BOTTALK_WEB_PASSWORD", "")
    try:
        client = Client(args.url)
        if not client.target.port:
            parser.error("provide a loopback URL with an explicit port")
    except ValueError as error:
        parser.error(str(error))
    results = benchmark(client, **settings)
    if baseline is not None:
        for size, group in results.items():
            for name, metrics in group["timings"].items():
                before = baseline["results"][size]["timings"][name]
                metrics["change_pct"] = {
                    key: round(100 * (metrics[key] / before[key] - 1), 2)
                    for key in ("p50_ms", "p95_ms", "requests_per_second") if before[key]
                }
    text = json.dumps({"settings": settings, "results": results}, indent=2)
    if args.report:
        args.report.write_text(text + "\n", encoding="utf-8")
    print(text)


if __name__ == "__main__":
    main()
