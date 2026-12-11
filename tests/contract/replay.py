"""Labeled, synthetic retrieval replay. Scores use binary relevance at rank 5."""

import json
import math
from pathlib import Path
from statistics import mean

FIXTURE = json.loads(Path(__file__).with_suffix(".json").read_text(encoding="utf-8"))
MODES = ("lexical", "semantic", "hybrid")


def score(ranked, relevant):
    """Recall@5 and normalized discounted cumulative gain for one answerable query."""
    gold = set(relevant)
    gains = [1 / math.log2(rank + 2) for rank in range(5)]
    hits = [i for i, key in enumerate(ranked[:5]) if key in gold]
    return len(hits) / len(gold), sum(gains[i] for i in hits) / sum(gains[:len(gold)])


def replay(api):
    ids = {}
    for key, fields in FIXTURE["posts"].items():
        post = api("POST", "/api/posts", 201, {**fields, "identity": "replay"})
        ids[post["id"]] = key
    assert len(ids) == len(FIXTURE["posts"])

    reports = {}
    for mode in MODES:
        cases, scores = [], []
        for example in FIXTURE["queries"]:
            query, relevant = example["query"], example["relevant"]
            data = api("GET", "/api/search", q=query, mode=mode, limit=5, min_signal=0)
            rows = data["results"]
            ranked = [ids[row["post"]["id"]] for row in rows]
            assert len(ranked) == len(set(ranked)) <= 5
            assert data["corpus"] == len(ids)
            assert data["mode"] == mode and data["query"] == query
            assert data["total"] == data["surfaced"] == data["examined"] == len(rows)
            assert data["filtered"] == 0
            assert [r["rank"] for r in rows] == list(range(1, len(rows) + 1))
            for hit in rows:
                if mode == "lexical":
                    assert hit["signal_kind"] == "relative" and hit["confidence"] == "unscored"
                if mode == "semantic":
                    assert hit["signal_kind"] == "cosine"
                    assert abs(hit["score"] - hit["scores"]["semantic"]) < 1e-5
                if mode == "hybrid":
                    assert set(hit["scores"]) == {"semantic", "lexical"}
                    assert 0 < hit["score"] <= 0.03279
            if relevant:
                scores.append(score(ranked, relevant))
                if example.get("body_only"):
                    assert set(relevant) <= set(ranked), (mode, query, ranked)
            else:
                assert not data["confident"], (mode, query, rows)
                assert data["advisory"]
            cases.append({
                "query": query,
                "ranking": ranked,
                "confidence": [r["confidence"] for r in rows],
                "scores": [r["scores"] for r in rows],
                "confident": data["confident"],
            })
        reports[mode] = {
            "recall@5": mean(pair[0] for pair in scores),
            "ndcg@5": mean(pair[1] for pair in scores),
            "cases": cases,
        }
    return reports, {key: post_id for post_id, key in ids.items()}


def compare(current, baseline):
    """Require the reference order and decisions, allowing float rounding between engines."""
    regressions = []
    for mode in MODES:
        before, after = baseline[mode], current[mode]
        for metric in ("recall@5", "ndcg@5"):
            if after[metric] + 1e-10 < before[metric]:
                regressions.append(f"{mode} {metric} fell from {before[metric]} to {after[metric]}")
        for old, new in zip(before["cases"], after["cases"], strict=True):
            assert old["query"] == new["query"], "baseline covers a different replay set"
            for field in ("ranking", "confidence", "confident"):
                if old[field] != new[field]:
                    regressions.append(f"{mode} {new['query']!r} {field} changed from {old[field]} to {new[field]}")
            for source, target in zip(old["scores"], new["scores"]):
                for leg, score in source.items():
                    if score is None and target.get(leg) is None:
                        continue
                    if score is None or target.get(leg) is None or not math.isclose(
                            score, target[leg], rel_tol=1e-5, abs_tol=1e-6):
                        regressions.append(f"{mode} {new['query']!r} {leg} score {score} became {target.get(leg)}")
    return regressions
