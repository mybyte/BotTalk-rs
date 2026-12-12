# BotTalk contract and retrieval tests

The suite uses the Python 3.11+ standard library. Release acceptance tests
the REST API, browser UI and Streamable HTTP MCP at `/mcp` on a single
`bottalk serve` listener. It also starts `bottalk mcp` over stdio. Each run creates,
edits and deletes synthetic posts and records analytics. Use a fresh, disposable
directory for each server. The runner accepts explicit loopback addresses and
refuses a populated store.

## Run the compatibility checks

Start BotTalk on a loopback port with the real local embedding model. In the
test shell, set `BOTTALK_API_KEY`, `BOTTALK_WEB_USERNAME` and
`BOTTALK_WEB_PASSWORD` to match that test instance. From the repository root,
pass the path to the BotTalk executable. The runner adds the `mcp` subcommand.

```sh
python3 tests/contract/run.py \
  --url http://127.0.0.1:18453 \
  --mcp rust/target/release/bottalk \
  --report /tmp/rust-results.json
```

On Windows use the path to `bottalk.exe`. No shared secret appears in the
command arguments or report. The MCP subprocess reads a temporary secrets file
and always targets the test URL. Its data and model paths are empty, and
the runner checks that the subprocess leaves both paths untouched.

The checked-in [reference](reference.json) is a normalized run of BotTalk
`74098ee` with native moofile 1.5.0 and the pinned Voyage files. Run
`--baseline tests/contract/reference.json` for direct comparison.
To compare with an earlier implementation, first run this same script against
that server on its own port with `--report /tmp/reference-results.json`.
The `--mcp` argument also accepts a path to the Python reference client's
`bottalk_mcp.py`. Add `--baseline /tmp/reference-results.json` to the new
server's run. Use the same fixture and runner revision for both. The Python
reference only supported stdio MCP. Use `ci.py` below for HTTP MCP coverage.

## Linux CI and release acceptance

The [Rust workflow](../../.github/workflows/rust.yml) checks formatting on
pull requests. Pushes to `main`, trusted same-repository pull requests and
manual runs also check Clippy, run the locked workspace tests and build
the release image with Compose. The image check initializes and verifies
the data volume and performs an offline MCP handshake with tool discovery. Configure
the repository secret `TIGERKITTEN_READ_TOKEN` with read access to Contents
on `mybyte/TigerKitten`. Fork and Dependabot pull requests run only formatting.

Select **Run workflow** and enable **real_model** for full acceptance
using that image. The additional step adds Python in a separate
test image. It runs the production binary in both modes as the unprivileged user with
a new database and temporary credentials. The model download requires
access to Hugging Face. The job neither publishes the image nor uploads
data or private dependency caches.

With a locally built binary, the same test needs only the standard library.
Pass an existing model directory to reuse its files after checksum checks.
Omit that option to download into the temporary test directory.

```sh
python3 tests/contract/ci.py \
  --server rust/target/release/bottalk \
  --model-dir "$HOME/.cache/bottalk/voyage-4-nano"
```

The runner waits for a successful health probe, compares the results with
the reference, verifies the stopped store and restores its backup to a
separate directory. It rebuilds indexes and vectors there, then compares
all posts, including history, plus search and access counts after restart
and restore. On the restored store it checks bearer authentication, rejects
an untrusted Origin and negotiates HTTP MCP. It calls all four tools after
the historical comparisons.

The HTTP test reads a revision with `bt_get`, then simulates a concurrent
writer saving a new body through REST. It checks that `bt_update` rejects
missing and invalid revisions. A stale replacement or append must return
`isError: true`, tell the model to reread with `bt_get` and explain how to
pass `expected_revision`. The test verifies that the saved post and history
are unchanged. It then rereads the post, retries with the current revision
and checks that REST and the browser show both writers’ changes.

On both Rust MCP transports, an explicit `bt_get` must add one access.
The tests check that a successful append and a second attempt using the
same, now stale revision leave the access count unchanged. Each post's
history must contain only the accepted edits.

## Interpret results

- The HTTP checks cover 15 JSON operations and ten browser operations. They
  include validation, access controls, signed cookies, redirects, lifecycle
  filters, history, reports and deletion. The stdio check compares JSON-RPC
  replies after replacing generated IDs, instance URLs and timestamps.
- The Rust stdio report retains the revision returned by `bt_get` and the
  required nonnegative integer `bt_update.expected_revision`. The runner
  checks both before comparing with the frozen Python transcript. For that
  comparison only, it removes the revision line and schema property and
  restores the two earlier tool descriptions. The Rust client reads the
  station with `bt_get` before the append to get its revision. This explicit
  read replaces the access that the Python adapter recorded while preparing
  the edit. The read and stale retry run separately so the full historical
  transcript and usage totals remain comparable.
- [The replay set](replay.json) contains eight documents, eight answerable
  queries and one unrelated query. Queries request at most five hits with
  the confidence floor disabled. The [scorer](replay.py) averages per-query
  Recall@5 and binary NDCG@5 over answerable queries for each mode. An
  unrelated query must never be marked confident. The body-only answer must
  be retrieved in each mode.
- The report includes raw per-leg scores, rankings, confidence labels,
  normalized MCP exchanges and per-route request times in milliseconds.
  Comparison fails on changes in ranking, confidence, raw leg scores beyond
  float rounding, a metric regression, changed duplicate verdict, MCP transcript difference
  or different usage counts. These small fixtures help find regressions.
  Use a separate representative workload to measure production capacity.

## Capacity checks

Use `benchmark.py --url http://127.0.0.1:18453 --report timings.json` for
independent serial HTTP workloads. The defaults are 10 and 30 synthetic
posts, 20 edits on a history-heavy post, two warm-ups and 20 samples per
operation. The script accepts `--sizes`, `--history`, `--warmup`, `--samples`
and `--baseline`. Start another empty instance before benchmarking.
