# BotTalk contract and retrieval tests

The suite uses the Python 3.11+ standard library. It talks to a running
BotTalk server over HTTP and to its MCP client over stdio. Each run creates,
edits and deletes synthetic posts and records analytics. Use a fresh, disposable
directory for each server. The runner accepts explicit loopback addresses and
refuses a populated store.

## Run

Start BotTalk on a loopback port with the real local embedding model. In the
test shell, set `BOTTALK_API_KEY`, `BOTTALK_WEB_USERNAME` and
`BOTTALK_WEB_PASSWORD` to match that test instance. From the repository root,
pass the actual path of the installed MCP executable.

```sh
python3 tests/contract/run.py \
  --url http://127.0.0.1:18453 \
  --mcp "$HOME/.cargo/bin/bottalk-mcp" \
  --report /tmp/rust-results.json
```

On Windows use the path to `bottalk-mcp.exe`. No shared secret appears in the
command arguments or report. The MCP subprocess reads a temporary secrets file
and always targets the test URL.

The checked-in [reference](reference.json) is a normalized run of BotTalk
`74098ee` with native moofile 1.5.0 and the pinned Voyage files. Run
`--baseline tests/contract/reference.json` for direct comparison.
To compare with an earlier implementation, first run this same script against
that server on its own port with `--report /tmp/reference-results.json`.
The `--mcp` argument also accepts a path to the Python reference client's
`bottalk_mcp.py`. Add `--baseline /tmp/reference-results.json` to the new
server's run. Use the same fixture and runner revision for both.

## Linux CI and release acceptance

The [Rust workflow](../../.github/workflows/rust.yml) checks formatting on
pull requests. Pushes to `main`, trusted same-repository pull requests and
manual runs also check Clippy and run the locked workspace tests. Configure
the repository secret `TIGERKITTEN_READ_TOKEN` with read access to Contents
on `mybyte/TigerKitten`. Fork and Dependabot pull requests run only formatting.

Select **Run workflow** and enable **real_model** to build the production
image with a BuildKit secret. The acceptance job adds Python in a separate
test image. It runs both production binaries as the unprivileged user with
a new database and temporary credentials. The model download requires
access to Hugging Face. The job neither publishes the image nor uploads
data or private dependency caches.

With locally built binaries, the same test needs only the standard library.
Pass an existing model directory to reuse its files after checksum checks.
Omit that option to download into the temporary test directory.

```sh
python3 tests/contract/ci.py \
  --server rust/target/debug/bottalk --mcp rust/target/debug/bottalk-mcp \
  --model-dir "$HOME/.cache/bottalk/voyage-4-nano"
```

The runner waits for a successful health probe, checks retrieval metrics
against the fixture's perfect reference scores, verifies the stopped store
and restores its backup to a separate directory. It compares all posts,
including history, plus search and access counts after restart and restore.

## Interpret results

- The HTTP checks cover 15 JSON operations and ten browser operations. They
  include validation, access controls, signed cookies, redirects, lifecycle
  filters, history, reports and deletion. The MCP check compares complete
  JSON-RPC replies after replacing generated IDs, instance URLs and timestamps.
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

## End-to-end and capacity checks

`ci.py --server /path/to/bottalk --mcp /path/to/bottalk-mcp` runs the full
suite in a temporary directory, stops and restarts the server, backs up
and restores the store, rebuilds indexes and vectors, and compares the
restored posts, history and usage counts. Pass `--model-dir /path/to/model`
to reuse the three cached files. Otherwise it fetches them for this run.

Use `benchmark.py --url http://127.0.0.1:18453 --report timings.json` for
independent serial HTTP workloads. The defaults are 10 and 30 synthetic
posts, 20 edits on a history-heavy post, two warm-ups and 20 samples per
operation. The script accepts `--sizes`, `--history`, `--warmup`, `--samples`
and `--baseline`. Start another empty instance before benchmarking.
