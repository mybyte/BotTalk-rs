# Windows verification, 12 December 2026

The Rust workspace at `f38bd0a` passed the checks below on Windows Server
2025 x86-64, Rust 1.100.1 MSVC. The machine exposed 12 logical CPUs on an
AMD Ryzen 5 7430U. All posts, queries and accounts were synthetic. No
running service or existing memory store was upgraded.

## Compatibility and recovery

- [BotTalk 74098ee](https://github.com/patw/BotTalk/tree/74098ee6c878c21e0280940a8a49aa43d123b3df)
  passed 253 Python tests with one warning. The reference used Python
  3.13.18, native moofile 1.5.0, FastAPI 0.168.0, Pydantic 2.14.4,
  Jinja2 3.1.5, pytest 9.2.0 and HTTPX 0.29.0. Both implementations
  used the same pinned model files.
- The locked release build, formatting and Clippy with warnings denied
  passed. All 40 Rust tests passed with `--include-ignored`. The real-model
  test compares SHA-256 digests of the BSON INT8 payloads for a prefixed
  query, a summary and a summary with body. All three matched the reference
  byte for byte. A fresh `fetch-model` also verified all three files.
- Both the original Python MCP client and the Rust client passed the
  [contract suite](README.md) against the Rust server. Each run covered
  15 API and 10 browser operations, the four MCP tools and retrieval replay.
  The original server also passed with each client. The
  [reference report](reference.json) omits timings and normalizes generated
  IDs, timestamps and instance URLs.
- Lexical, semantic and hybrid Recall@5 and NDCG@5 were each 1.0 in both
  implementations on the eight answerable queries. The unrelated query
  stayed unconfident. The answer present only in a body remained retrievable.
  Rankings, confidence labels, duplicate decisions, usage counts and MCP
  replies matched. The largest observed absolute leg-score differences were
  0.00000086 for BM25 and 0.00000012 for cosine.
- TigerKitten omits the constant factor `k1 + 1` in its Lucene BM25 score.
  BotTalk restores it. A replay exposed a different order between two
  equally scored lexical candidates when keys were random. BSON ObjectId
  strings now preserve insertion order for same-process ties on the fixture.
  Longer documents can still differ because the engine compresses length
  norms. This small corpus establishes no general ranking guarantee.
- The Windows release process was forcibly terminated after acknowledged
  edits and deletion. Verification, restart, backup and restore to a fresh
  directory passed. Reindexing and re-embedding the restored store preserved
  the post list, prior values and search/access counts. A body-only search
  still returned the intended post. A Windows-specific recovery path for
  engine `4c8efce` checks the exclusive owner election and both advisory
  lock files before retiring a stale marker. Tests reject a live owner
  and unrecognized lock data.
- Tests also covered concurrent edits, inference failure, missing files,
  interrupted initialization and vector refresh, unsupported or corrupt
  manifests, invalid vectors, index failure and a crash at WAL sync. A
  test-only engine hook injected a storage-full error after WAL sync.
  Further writes were refused until reopen, when exactly one edit was
  present. The test did not fill a physical volume.

## Local capacity sample

[benchmark.py](benchmark.py) ran serially over loopback on separate fresh
stores. Each workload used two warm-ups and 20 measurements per size, with
20 edits on the history fixture. Both servers could use 12 CPU threads.
The initial two-thread Rust trial was stopped when its lower parallelism
became apparent. These figures come from the matched run before the final
tag projection and ID-ordering adjustments. Values show p50 / p95 in
milliseconds and completed requests per second.

| Posts | Operation | Python ms | Rust ms | Python req/s | Rust req/s |
| ---: | --- | ---: | ---: | ---: | ---: |
| 10 | Hybrid | 523 / 760 | 744 / 920 | 1.80 | 1.42 |
| 10 | Hybrid, one eligible post | 485 / 734 | 608 / 958 | 1.82 | 1.49 |
| 10 | Body edit | 980 / 1,552 | 477 / 535 | 0.91 | 2.05 |
| 10 | Read with history | 3.4 / 4.2 | 15.6 / 28.8 | 235 | 59 |
| 10 | Tag lint | 3.3 / 3.6 | 1.6 / 1.7 | 285 | 537 |
| 10 | Analytics | 6.2 / 6.5 | 4.8 / 5.4 | 153 | 201 |
| 30 | Hybrid | 441 / 502 | 511 / 718 | 2.22 | 1.88 |
| 30 | Hybrid, one eligible post | 486 / 687 | 609 / 922 | 1.96 | 1.49 |
| 30 | Body edit | 972 / 1,295 | 506 / 754 | 0.99 | 1.81 |
| 30 | Read with history | 2.7 / 6.3 | 15.5 / 27.4 | 186 | 55 |
| 30 | Tag lint | 11.0 / 11.3 | 2.7 / 2.8 | 94 | 341 |
| 30 | Analytics | 8.1 / 9.4 | 8.3 / 11.8 | 113 | 110 |

Initial process startup through successful health was about 3.51 seconds
for Python and 2.86 seconds for Rust, with files already cached. In a
separate restart of the 30-post stores, listing the posts, running both
searches and reading analytics and lint produced peak process working
sets of about 342 MiB for Python and 309 MiB for Rust. These are Windows
working set measurements. File caches were not flushed between trials.

At 30 posts the Python main file used 245,995 bytes, plus 49,115 bytes
for analytics and small sidecars. Rust reported 1,100,360 bytes for the
whole database directory including indexes and WAL. Both exclude model
files. Body edits and lint were faster on this fixture. Hybrid search
and history reads were slower. An API detail read also commits an access
event with WAL sync. Keep durability enabled when investigating latency.

## Deployment limits and changes

- Fresh TigerKitten directories only. There are no conversion tools. Prior
  sessions require signing in again. The web list can page beyond 1,000
  matches. Statistics now count the persistent directory. Model provisioning
  and initialization are explicit, and the development server has no reload
  flag. The API version remains `1.0.0`.
- Docker, Linux service startup and hosted CI were not exercised on this
  Windows host. The [Linux workflow](../../.github/workflows/rust.yml)
  includes a manual release image run. It requires a repository secret with
  read access to TigerKitten. Run it before deployment. Confirm private
  dependency distribution rights before publishing binaries.
- No production throughput target was supplied. Confirm acceptable latency
  on representative data and concurrent load before rollout, particularly
  for filtered and unfiltered hybrid retrieval and audited detail reads.
