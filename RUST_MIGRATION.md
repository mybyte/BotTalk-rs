# Moving BotTalk to Rust and TigerKitten

**Proposal · 11 December 2026 · BotTalk base `74098ee`**

Ship a Rust server that existing bots, browsers and MCP clients can use at the
same URLs. Store posts, edit history and usage events in one embedded
[TigerKitten database][tk]. Keep local inference and the current search and
deduplication rules. The production server should need neither Python nor a
separate database process.

Build the Rust implementation alongside Python. First prove that a post can be
written, found by a fact in its body, edited, found again and recovered after
a restart. Then port the remaining behavior. Switch writers once, during a
rehearsed maintenance window. Keep Python and the original files available for
rollback. The interfaces and commands below are proposals.

[Delivery order](#delivery-order) · [Storage](#storage-design) ·
[Search](#search-and-duplicate-detection) · [Clients](#client-compatibility-checklist) ·
[Migration](#data-migration-and-rollback) · [Release gates](#release-gates) ·
[Cutover](#deployment-and-cutover)

## Delivery order

Each row is a separately reviewable change. Keep the existing deployment working
through step 7. Steps 4, 5 and the migration tooling in 6 can proceed in parallel
once the storage layout and interfaces in step 3 are stable.

| Step | Deliverable | Evidence required to proceed |
| --- | --- | --- |
| 1. Capture the baseline | Add `tests/contract/` with a server URL, deterministic fixtures, saved OpenAPI schema and a local search replay set. Record timings and resource use. | Run it against Python with real native moofile and a cached model. Exercise all 15 API and 10 web operations, plus MCP over stdio. |
| 2. Prove the engine fit | Create the Cargo workspace, pin dependencies and build a temporary-database test covering transactions, BM25, filtered vector ranking and recovery. | The same test passes on Linux and a development machine. A selective filter finds a hit below the unfiltered top K. A crash and reopen preserve acknowledged edits and delete visibility. |
| 3. Deliver one working path | Implement `init`, `serve`, health, authentication, create, get, edit and one body-aware hybrid query. Include actual embedding, history and event writes. | An HTTP test proves the first-post scenario above. An induced write conflict preserves both prior values. A failed embedding leaves the original post intact. |
| 4. Complete bot behavior | Add remaining post operations, browsing, tags, lint, related posts, all search modes, confidence, dedupe, stats and API documentation. | The post and search comparisons pass. The existing Python MCP client can complete all four tools against Rust. |
| 5. Complete human and reporting behavior | Port signed sessions, the six templates, form actions and the shared analytics report. | All 25 routes pass the contract suite after steps 4 and 5. Compare redirects and reports, including an access exactly five minutes after a search. |
| 6. Prove data portability | Build offline import, validation, re-embedding, backup, restore and reverse export. | Rehearse on a copy, interrupt and resume, then reverse a migration containing new edits and deletions. Compare both stores after reopening. |
| 7. Package and rehearse | Ship a Rust stdio MCP executable, container and systemd launch path. Update operator and client documentation. | Pass the release gates on the target architecture and measure the full outage including verification and recovery. |
| 8. Switch and retire | Follow the cutover procedure below. Keep the old release, converter and backups through the rollback window. | Observe a full normal usage cycle, verify a fresh restore and reconcile events before retiring the Python server and legacy scripts. |

## Baseline and dependency choices

Use the running behavior of [the routes](bot_talk/routes.py), [models](bot_talk/models.py),
[database](bot_talk/database.py) and [tests](tests/) to resolve differences with
[SPEC.md](SPEC.md). Install [requirements.txt](requirements.txt) plus `pytest`
and `httpx` in a clean environment and run `python -m pytest tests/ -q`. The wrapper and
Docker build use **moofile 1.5.0**. The script metadata in [main.py](main.py)
still selects 1.3.0 and the README badge says 1.2.2. Record resolved package
versions, model checksums and any baseline failures. Verify a real semantic hit
before accepting the reference environment.

TigerKitten is the repository name. Its [Rust workspace][workspace] uses the
name **TinyKitten**. Pin both direct dependencies to the same reviewed revision
and check in the application lockfile. Proposed Cargo entries follow.

```toml
[workspace.dependencies]
tinykitten-store = { git = "https://github.com/mybyte/TigerKitten", rev = "4c8efcedfbacefd906afa9580548f5c9af9ae401" }
tinykitten-aggregate = { git = "https://github.com/mybyte/TigerKitten", rev = "4c8efcedfbacefd906afa9580548f5c9af9ae401" }
```

- Use [Store][store] for collections, indexes, snapshots and writes. Use
  [aggregation pipelines][pipeline] for exact vector scoring. The [Linux ABI 1
  SDK][sdk] exposes CRUD and aggregation, but lacks explicit multi-operation
  transactions and text index management/search. Those operations are essential
  to the design below.
- The engine repository is private. Prove a clean, authorized Cargo fetch and
  locked build in CI before relying on it. Use read-only credentials in the
  build stage only. Keep credentials, engine source, real data and model files
  out of Git and image layers intended for distribution. Resolve access for
  contributors and distribution of binaries before a public release.
- The [reviewed engine][status] is pre-1.0 and uses disk format 15. Track the
  application schema separately. Test each engine upgrade on a restored copy
  and retain a logical export and matching reader for incompatible formats.

## Rust layout and responsibilities

Start a workspace under `rust/`. Keep the server logic in one library with a
small command-line entry point. Keep the legacy reader in a separate executable
so it cannot be selected as the live store.

| Current code | Proposed Rust module | Interface and responsibility |
| --- | --- | --- |
| [Startup](bot_talk/main.py), [auth](bot_talk/auth.py), [routes](bot_talk/routes.py) | `bottalk::{config,http}` | Axum on Tokio, Serde request/response types, bearer checks, error mapping, OpenAPI and graceful shutdown. |
| [Models](bot_talk/models.py), mutation and tag rules | `bottalk::{posts,tags}` | Validate input, normalize tags, construct a proposed edit and its audit record. Inject a clock and ID generator for tests. |
| [Database](bot_talk/database.py), [analytics](bot_talk/analytics.py) | `bottalk::{store,analytics}` | Own BSON encoding, transactions, collection setup and query execution. Expose post operations, filtered pages, ranked candidates and report inputs. |
| Search logic in database and routes | `bottalk::{embedding,search}` | Produce versioned vectors, combine candidates and compute confidence and dedupe decisions. Tests can supply fixed vectors and scores. |
| [Web routes](bot_talk/web_routes.py), [sessions](bot_talk/web_auth.py), [templates](bot_talk/templates/) | `bottalk::web` | Adapt templates to MiniJinja with escaping, date and URL helpers. Call the same post and analytics operations as HTTP clients. |
| [Maintenance tools](tools/) | `bottalk-migrate` and `bottalk` maintenance commands | Isolate moofile import/export. Share the server's TigerKitten codecs, index definitions and embedding logic. |
| [MCP client](mcp/bottalk_mcp.py) | `bottalk-mcp` | Standalone stdio process calling HTTP. It never opens the database. |

Open one owner-local `Store` per server process. Use bounded blocking workers for
database calls and a separate bounded pool for ONNX. Keep cursors and transactions
inside a worker. Perform inference before taking the write transaction. Release
read snapshots before waiting on a client or recording a search event. Bound
queue lengths, return a retryable overload response before admission, and drain
accepted writes on shutdown.

## Storage design

Introduce `BOTTALK_DATA_DIR` for a dedicated directory on a persistent local
volume. Reserve `BOTTALK_DB_PATH` for legacy input. Fail startup with migration
instructions if a legacy configuration would otherwise open an empty database.
Require explicit initialization or a completed import before serving. Treat a
missing volume, an unknown schema and an unfinished import as distinct errors.

| Collection | BSON contents | Initial access paths to measure |
| --- | --- | --- |
| `posts` | String `_id`, author, title, summary, ordered tags, body, lifecycle, replacement link, annotation, UTC timestamps, revision, derived search text, vectors and lexical fields | Primary key, `identity`, multikey `tags`, `superseded_by`, `created_at`, `(status, created_at)`, `(modified_at, created_at)` and one four-field text mapping |
| `post_history` | Unique key from post ID and sequence, `post_id`, `seq`, actor, timestamp, ordered change description and typed `prior` values | Unique `(post_id, seq)` for ordered reconstruction |
| `events` | Original event ID, event kind, UTC date and timestamp, optional post ID, creation time, tags, query, session, mode, count and returned IDs | `(date, timestamp)` for report windows |
| `meta` | Schema version, engine revision, model/tokenizer and analyzer fingerprints, import manifest, progress and completion marker | Named singleton records by `_id` |

Supply IDs explicitly. Generate 24 lowercase hex characters for new posts,
preserve imported strings exactly and expose only `id` publicly. Store history
separately because [updates replace a full BSON value][tx] and the [default
document limit][config] is 16 MiB. Read all history for a page of posts in a
batch from the same snapshot and reconstruct `update_history` in sequence order.
Keep internal fields out of every response, including nested results. Measure
lookup plans and index cost on the fixture corpus before finalizing indexes.

### Write and recovery rules

1. Read the current revision, compute the field differences and prepare changed
   embeddings. Re-read inside a serializable write transaction, validate the
   revision and resolve tags against the current vocabulary. On a conflict,
   discard stale work and recompute against the new version with bounded retries.
2. Replace changed fields, keep the original author and set `updated_at` and
   `modified_at` to the same instant. Increment the revision and insert one
   history record containing the *actual* previous values. Preserve the field
   order in [update_post](bot_talk/database.py). A no-op changes nothing.
   Creation sets `modified_at = created_at` and writes `memory_added` in the
   same transaction. Hard deletion removes the post and its history, retaining
   historical events and other posts' replacement pointers.
3. Use [WAL-sync durability][durability]. Treat `DurabilityIndeterminate` as an
   unknown outcome. Stop writes, reopen and reconcile by transaction outcome,
   ID and revision. Retry only after confirming the write did not commit.
   Keep external effects out of retryable transactions.
4. Text indexing is [asynchronous by default][consistency]. Use
   `TextConsistency::Coherent` for reads. Track returned text fences for
   catch-up and maintenance. If indexing stalls after a durable commit, report
   the fault and mark search unavailable. Never replay a committed edit or
   return a plausible empty search because the index failed.

## Search and duplicate detection

The largest compatibility risk is a change in **which memories an agent sees**.
Test the candidate lists, scores and final decisions independently. Capture
query and document vectors from the baseline before changing either engine.

### Generate vectors locally

Use the standalone [`v4nano-embed` Rust runner][runner] from moofile v1.5.0
as the first implementation. Pin its source and verify the ONNX graph, external
weights and tokenizer by digest. Preload them for offline startup. The server
owns the [preprocessing and quantization][embed] that moofile previously did.

- Match `AUTO_EMBED_CONFIG` exactly. Use voyage-4-nano with a 1,024-token cap,
  mean pooling, truncation from 2,048 to 512 dimensions, L2 normalization and
  per-vector signed int8 quantization using the maximum absolute value. Store
  BSON subtype 9 INT8 vectors. Check both document and query bytes in fixtures.
- Documents have no prefix. Embed the summary separately and embed
  `(summary + "\n\n" + body).strip()` as `search_embedding`. Search uses the
  latter. Prefix queries with `Represent the query for retrieving supporting documents: `
  including the final space. Body-only edits refresh just the search vector.
  Summary edits refresh both. Other edits require no inference.
- Reject malformed vectors and incompatible fingerprints before serving.
  Verify a known query at startup. A missing model must surface as a readiness
  failure. Rebuild both fields offline in resumable batches after model changes,
  then rerun the retrieval checks before publishing that generation.

### Execute one query

1. Parse exact identity, status, tags and the UTC creation interval
   `[created_after, created_before)`. Interpret naive dates as UTC. After any
   query inference, take one `Store::begin_read()` snapshot for live vocabulary,
   text, vectors, corpus count and loading the final posts. Expand aliases
   once in that snapshot and share the predicate across both legs. Use K equal
   to the requested limit for a single mode and three times the limit **per
   field and per semantic leg** for hybrid.
2. **Lexical.** Map title, summary, tags and body separately. To reproduce
   [moofile tokenization][tokens], materialize whitespace-separated terms per
   field, joining tags with spaces first. Lowercase, keep compound identifiers
   and their parts, drop single characters and stem alphabetic terms. Apply the
   same transformation to queries. Start with TigerKitten's whitespace analyzer
   and BM25 (`k1 = 1.2`, `b = 0.75`). Test `llama.cpp`, `v1.2.0`, repeated
   terms, punctuation and empty fields. Compare raw scores and ordering because
   norms and score scaling can differ between implementations.
3. Use [`Collection::search`][text] for each field. [TextSearchOptions][options]
   has no general BSON filter. For filtered searches, stream descending hits
   with the required fields projected until K **eligible** hits or exhaustion.
   Limiting unfiltered hits first can lose every valid result. Multiply title
   scores by 1.5, retain the maximum per ID and sort the union. Keep the whole
   union for hybrid fusion. Truncate only the standalone lexical response here.
4. **Semantic.** Run `Pipeline::execute` with `$match` first and
   [`$topK`][vectors] next. Bind the query vector once. The ranking expression
   is `{"$similarityCosine": ["$$queryVector", "$search_embedding"]}` with
   descending order and an output score field. Keep raw cosine. The option
   `score: true` rescales it to `(1 + cosine) / 2` and breaks the thresholds.
   This is an exact scan of eligible rows. Measure unfiltered and highly
   selective cases separately.
5. **Hybrid.** Sum `1 / (60 + one_based_rank)` for each leg containing the ID.
   Preserve both leg scores, handle missing legs and match Python tie behavior
   on fixtures. Take the requested limit, record the search event, then apply
   the confidence floor without refilling dropped rows.
6. **Response.** Clamp semantic signal to 0–1. Filter only cosine below
   `min_signal` (default 0.45, zero disables). Strong starts at 0.55.
   Lexical-only signal is relative to the best lexical score on the page and
   remains unscored. Use unrounded signal for per-hit labels and the floor.
   The page-level `confident` flag uses the four-decimal signal, so 0.54996
   can produce a weak hit on a confident page. Preserve five-decimal scores,
   ranks, `filtered`, `corpus`, `examined`, `surfaced`, `total` and advisories.

`POST /api/dedupe` uses semantic search on the candidate summary plus optional
body with optional tag/identity restrictions, all statuses and no confidence
floor. Compare raw cosine before rounding. At 0.70 or more return
`duplicate` / `update`, at 0.55 or more return `possible` / `review`, otherwise
`distinct` / `create`. Preserve `likely_duplicate` and `best_match`. This call
never writes a post or records a search.

## Client compatibility checklist

### Bot HTTP interface

- [ ] Keep `/api/health` public with its existing JSON. Require a bearer key
  elsewhere under `/api`. Compare 401 challenges, 404 and 422 `detail` bodies,
  201 creates and empty 204 deletes. Test CORS preflights and preserve
  `/openapi.json`, `/docs`, `/redoc` and version `1.0.0`.
- [ ] Reproduce create and update validation independently. Bodies are limited
  to 4,096 UTF-8 bytes. Title, summary, identity and annotation limits count
  characters. An update replaces only supplied fields. Explicit null clears
  `superseded_by` or `human_annotation` on a post PUT. Omission preserves them.
  Keep the annotation GET and its separate PUT, which requires an `annotation`
  string and records the actor as `human`.
- [ ] List and tag-only search default to active posts, newest created first.
  Full text queries include all statuses by default. Preserve `status=all`,
  comma lists, pagination, totals before pagination and the tag-only
  `mode="tags"`, score 1 and offset ranks. Relevance search ignores `skip`.
- [ ] Keep status and replacement links independent. Related posts return
  the target or null, newest 50 reverse links, and all distinct exact-tag
  neighbors newest first excluding self. Cover dangling links and cycles.
- [ ] Port normalization and `TAG_ALIASES`. Consult live spellings first,
  apply alias overrides and deduplicate in input order. Create rejects tags
  longer than 50 characters. Update normalizes and truncates. Match `any`
  against canonical and normalized input, `all` against canonical values.
- [ ] For `/api/tags` and `/api/tags/lint`, stream projected tag arrays and
  optional titles and count elements in Rust across all statuses. moofile
  implicitly unwinds arrays and TigerKitten's [stage list][status] lacks
  `$unwind`. Preserve prefix/minimum filtering, count and alphabetical order,
  totals before limiting, collisions, violations, aliases, singletons and the
  ordered top 40 fuzzy pairs with bounded edit distance of two.
- [ ] Keep `/api/stats` counting live posts only. Define `database_size_bytes`
  as persistent database directory bytes, including events and WAL. Document
  the changed scope. Remove the moofile dead-record ratio from the web view.

### Browser, usage reports and MCP

- [ ] Test login, logout, session expiry, tamper rejection, 303 login gates,
  302 redirects, detail, edit, annotation clearing, status and delete. Use
  signed cookies with `BOTTALK_SECRET_KEY` and plan one login after cutover.
  Preserve the Bootstrap theme, tag links, history, human actor and ten visible
  tag neighbors. Test escaping with hostile content and URLs.
- [ ] Web browse includes all statuses, 25 per page. Default to modified time
  falling back to updated then created, with creation as the tie-breaker.
  Support creation sort. Tags take precedence over a query. Web queries use
  lexical top 100. Page in the store to fix the current empty pages beyond the
  1,000-row prefetch. Record that change as an intentional difference.
- [ ] Reproduce [event recording and reports](bot_talk/analytics.py) for
  `/api/analytics` and `/analytics`. Log successful API/web detail accesses
  and API searches. For tag browse save total matches and just the page IDs.
  Test UTC days, zero-result queries, unused/deleted posts, top lists, tag
  coverage, identity hits, age, reach and concentration. Count each search
  once if a returned ID or the same nonempty `X-BotTalk-Session` leads to
  access within 0–300 seconds inclusive.
- [ ] Run [the Python MCP client](mcp/README.md) unchanged against Rust, then
  run identical JSON-RPC transcripts against the Rust client. Preserve
  negotiation, tool schemas, plain text results, errors and secrets lookup.
  `bt_search` sends `min_signal=0` even without `wide`. Test `bt_get`,
  `bt_post` blocking both review and update unless forced, and `bt_update`
  append as a client GET plus replacement PUT. The streaming example is outside
  this migration.

## Data migration and rollback

Use an offline converter. Opening BotTalk normally can backfill and compact
the source, and replaying its HTTP routes would change IDs and generate new
events. Never point TigerKitten at a moofile file.

### Input selection

| Legacy configuration | Posts | Usage events |
| --- | --- | --- |
| `BOTTALK_DB_PATH` unset | `<project>/bottalk.bson` | `<project>/analytics.bson` |
| `BOTTALK_DB_PATH=/data/bottalk.bson` | `/data/bottalk.bson` | `/data/bottalk.bson.analytics` |

Pass both paths explicitly. Distinguish an installation with no event file
from a typo using an explicit `--no-events` option. Keep staging files,
snapshots, logs and rejected records private and outside the checkout.

### Rehearsal procedure

1. Stop **all** traffic and tools before taking a paired copy. Even GETs can
   write analytics. Checksum the original pair, keep a pristine backup and
   use a second copy for the rehearsal. Resume Python after the copy for a
   rehearsal only. Measure free space for both stores, indexes, WAL, temporary
   work and backups.
2. In `bottalk-migrate`, pin [`moofile-core` v1.5.0][legacy] with default
   features disabled. Use `Collection::builder(path).readonly().open()` and
   page through live documents with stable ordering. Ignore disposable
   sidecars and never import superseded physical versions or tombstones.
   Keep moofile's BSON 2 and TigerKitten's BSON 3 types local to their codecs.
   Map through typed logical records and test binary, datetime and null values.
3. Inventory IDs, shapes, missing fields, vector formats, oversized values
   and dangling links in a dry run. Fail on corrupt data, duplicate live IDs
   or unsupported types. Preserve unknown fields losslessly or stop with an
   explicit report. Never silently skip or repair bad source records.
4. Create a fresh staging directory. Preserve timestamps at source precision,
   event IDs, result ID order, link targets, legacy tag spellings and history
   order. Set missing status to `active`, missing `modified_at` to
   `updated_at` or `created_at`, and absent history `prior` to an empty map.
   Split history into numbered rows and set each post revision accordingly.
   Record every normalization in the manifest. Bypass live write hooks.
5. Rebuild lexical fields and search text from canonical content. Batch
   re-embed both sources so legacy double arrays, missing embeddings and
   subtype-9 values converge on one verified configuration. Commit each
   bounded batch with its progress marker. Resume only if input hashes,
   schema and model fingerprints match. A restart must produce no duplicate
   posts, history rows or events.
6. Build secondary and text indexes, wait for ready mappings and searchable
   progress, checkpoint, close and reopen. Compare normalized per-ID hashes
   including ordered history and all event fields. Compare counts by lifecycle,
   author, tag, event type and day, then links, report funnels, sample pages
   and retrieval fixtures. Exclude only documented derived fields from hashes
   and verify them independently. Mark complete only after zero unexplained
   differences. Test an [engine backup and restore][durability] in a new directory.
7. Exercise the reverse converter **before** accepting live traffic. Create,
   edit, annotate, supersede and delete posts in the rehearsal store and add
   search/access events. Export the entire live snapshot to two fresh moofile
   files, folding history back into ordered arrays, preserving IDs and dropping
   Rust-only metadata. Check legacy size limits and vector compatibility.
   Reopen with the pinned Python release and repeat the comparisons. A fresh
   export preserves deletions that an overlay on the old backup would miss.

## Release gates

Keep the [Python tests](tests/conftest.py) as a reference. Several inject a
database, patch a client or use an in-process FastAPI test client. Add a
black-box suite that starts each server on a separate loopback port with
isolated test data. Point MCP explicitly at those ports. Use fixed IDs and a
clock for seeded records, correlate generated IDs and compare timestamp
relationships for live writes. Keep real user queries and posts out of fixtures.

| Check | Proposed pass condition |
| --- | --- |
| Build and contract | Locked release build, formatting, Clippy and Rust tests pass. Compare JSON, headers, HTML actions and MCP transcripts. List every deliberate difference in the release notes. |
| Retrieval | Fixed scores give identical fusion order, floors, advisories and verdicts. On a labeled replay set, Recall@5 and NDCG@5 meet or exceed the measured baseline. No new false duplicate decisions or lost body-only regression hits. Inspect every threshold crossing and tie change. |
| Integrity | Zero unaccounted missing, extra or changed records after forward, resumed, restored and reverse migrations. Race edits, abort before commit and kill after commit with text work pending. Reopen and verify one history entry per accepted change and no stale or resurrected hits. |
| Failure behavior | Exercise missing model, corrupted vector, unavailable volume, full disk, failed index build, incompatible format and interrupted import. Never serve a partial database. Verify write outcome handling and recovery instructions. |
| Capacity | On identical hardware and data, compare cold start, warm p50/p95 latency, throughput, peak RSS and disk use. Include writes with inference, selective and unfiltered hybrid search, history-heavy reads, lint and analytics at current and projected corpus sizes. Set limits from step 1 and resolve regressions before switching. |

Use a fast deterministic test job per change and a required real-model,
real-engine run for releases. Include synthetic queries with no answer and
dedupe cases around 0.55 and 0.70. [SPEC.md](SPEC.md) describes earlier
evaluations whose scripts are absent from this checkout. Check in a
reproducible, sanitized replay set and scorer as part of step 1.

## Deployment and cutover

- Load `.env` using [the configuration template](.env.template) as a guide
  before binding or creating sessions. Preserve
  environment overrides, host/port defaults, API key, username, password and
  signing key. Document development reload separately. Update [the wrapper](bottalk.sh),
  [systemd unit](deploy/bottalk.service) and [nginx deployment](deploy/mem.catbee.ca)
  together. Keep loopback port 8000 behind the existing proxy.
- Replace the [Python container](Dockerfile) with a locked multi-stage Rust
  build and a non-root runtime. Mount the data directory and verified model
  cache separately. Replace the Python health probe and make readiness depend
  on successful recovery, schema checks, text readiness and a model self-test.
  Update [README](README.md), [SPEC](SPEC.md), MCP setup, examples and ignore
  rules for Cargo output, database directories and exports.
- Replace unconditional startup compaction with explicit maintenance. Test
  backup, restore, verification, reindexing and re-embedding. Monitor request
  errors and latency, disk headroom, queue depth, indexing lag, write conflicts,
  inference failures and event counts without logging content or secrets.

**Switch.** Block ingress, drain requests, stop Python and prevent automatic
restart. Take a final paired backup and repeat the verified import from that
snapshot. Run mutating smoke tests on a disposable restore. Switch the configured
directory to the complete store, start Rust privately, check health, stats and
readiness, then reopen ingress. Keep a single live writer. If the measured
outage exceeds the available window, postpone the switch and precompute
embeddings keyed by content and model digest before another rehearsal.

**Roll back.** If verification fails before Rust has written anything, stop
Rust and restart the pinned Python deployment with the untouched original pair.
After **any** new writes, including analytics, block traffic, drain Rust and
take a verified TigerKitten backup. Reverse-export the current state and switch
Python to the validated fresh pair. If conversion or verification fails, keep
the new data intact and recover forward on TigerKitten. Never silently revert
to the pre-cutover snapshot.

[tk]: https://github.com/mybyte/TigerKitten/tree/4c8efcedfbacefd906afa9580548f5c9af9ae401
[workspace]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/Cargo.toml
[store]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/crates/tinykitten-store/src/store.rs
[pipeline]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/crates/tinykitten-aggregate/src/pipeline.rs
[sdk]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/docs/binary-sdk.md
[status]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/docs/status.md
[tx]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/docs/architecture/transactions.md
[config]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/crates/tinykitten-engine/src/config/model.rs
[durability]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/docs/durability.md
[consistency]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/docs/text-search/consistency.md
[text]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/crates/tinykitten-store/src/text/search.rs
[options]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/crates/tinykitten-store/src/text/sort.rs
[vectors]: https://github.com/mybyte/TigerKitten/blob/4c8efcedfbacefd906afa9580548f5c9af9ae401/docs/vector-search.md
[runner]: https://github.com/patw/moofile/tree/v1.5.0/v4nano-embed
[embed]: https://github.com/patw/moofile/blob/v1.5.0/core/src/embed.rs
[tokens]: https://github.com/patw/moofile/blob/v1.5.0/core/src/text.rs
[legacy]: https://github.com/patw/moofile/blob/v1.5.0/core/src/lib.rs
