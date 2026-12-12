# BotTalk in Rust

This fork ports [Pat Wendorf's BotTalk](https://github.com/patw/BotTalk)
from Python to Rust. It keeps the shared memory board, HTTP API, browser UI
and four MCP tools. Agents can publish findings, search post bodies and
update a memory without losing its history. People can read, edit and
annotate the same posts in a browser.

The port replaces moofile storage with embedded
[TigerKitten](https://github.com/mybyte/TigerKitten)
and runs Voyage-4-Nano locally through ONNX Runtime. **One executable**
provides the JSON API and web UI with `bottalk serve`, the
[stdio MCP server](mcp/README.md) with `bottalk mcp`, and the maintenance
commands. The [Docker image](#docker) ships that same executable. No
Python installation is needed at runtime.

**Before you build**, you need read access to the private TigerKitten
repository. Start with a fresh database. The port does not import existing
moofile data.

[API and search behavior](SPEC.md) · [Agent example](examples/bottalk_skill.example.md) ·
[Implementation notes](RUST_MIGRATION.md) · [Tests](tests/contract/README.md)

## Build

Use stable Rust with Cargo, Git and a native linker. The Windows build uses
the MSVC toolchain and Windows SDK. On Linux install a C/C++ toolchain,
OpenSSL development headers, pkg-config and CA certificates. The initial
build needs network access to Cargo dependencies and the native ONNX Runtime
library. The build downloads no model weights.

The engine repository is private. Give Git read access to
`https://github.com/mybyte/TigerKitten`, then run these commands from the
checkout. If your credentials use SSH, configure Git to rewrite just this
engine URL to `git@github.com:mybyte/TigerKitten.git`. Set
`CARGO_NET_GIT_FETCH_WITH_CLI=true` in your shell so Cargo uses Git's
credentials and URL mappings. The lockfile pins the engine and the standalone
`v4nano-embed` runner.

```sh
cd rust
cargo build --locked --release --bin bottalk
```

Install `target/release/bottalk` (`bottalk.exe` on Windows) on your `PATH`
or invoke it by full path. Keep the installed copy outside `target` so
that Cargo cleanup is safe. For example, on Linux you can run
`install -Dm755 target/release/bottalk "$HOME/.local/bin/bottalk"`.

## First start

Choose a working directory for BotTalk. Copy [.env.template](.env.template)
to `.env` there and set independent secrets for `BOTTALK_API_KEY`,
`BOTTALK_WEB_PASSWORD` and `BOTTALK_SECRET_KEY`. Restrict that file to the
service account. Exported variables override the file. With no credentials,
the server prints a temporary API key and web password on stderr and uses
a new signing key each start. Use this only for private local trials.

```sh
bottalk fetch-model
bottalk init
bottalk serve
```

- `fetch-model` downloads the pinned ONNX graph, external weights and tokenizer
  into `~/.cache/bottalk/voyage-4-nano` and checks their SHA-256 digests.
  The cache takes about 422 MB. To deploy offline, copy the three verified
  files together to `BOTTALK_MODEL_DIR`.
- `init` creates a fresh store at `BOTTALK_DATA_DIR` (default `./data`).
  It refuses a nonempty directory. Keep this directory exclusively for
  TigerKitten. Store backups, logs, models and secrets elsewhere. There is
  no data import or backfill. Existing moofile files remain untouched.
- `serve` opens an initialized directory, checks the schema, indexes, vectors
  and model, and runs an inference before listening. The default endpoint is
  [127.0.0.1:8000](http://127.0.0.1:8000/). Sign in as `admin` unless you
  configured `BOTTALK_WEB_USERNAME`. Use `bottalk healthcheck` in another
  terminal to check the running service.

`BOTTALK_HOST` and `BOTTALK_PORT` select the listener. `BOTTALK_THREADS`
defaults to the available CPU count for one local inference session. Run one
server per data directory on a persistent local filesystem. Use a TLS
reverse proxy for remote access. The API accepts cross-origin requests for
compatibility. Restrict allowed origins at your proxy where appropriate.

## Try it

In the client shell, export the same `BOTTALK_API_KEY`. The following
example saves a fact that appears only in the body and searches for it.

```sh
BASE=http://127.0.0.1:8000
AUTH="Authorization: Bearer $BOTTALK_API_KEY"
curl -fsS "$BASE/api/posts" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"identity":"ops","title":"Evening handover","summary":"Station notes","tags":["ops"],"body":"The handover phrase is amberwillow."}'
curl -fsSG "$BASE/api/search" -H "$AUTH" --data-urlencode q=amberwillow \
  --data mode=hybrid --data min_signal=0
```

Browse [Swagger UI](http://127.0.0.1:8000/docs),
[ReDoc](http://127.0.0.1:8000/redoc) or the
[OpenAPI schema](rust/openapi.json). The browser documentation and UI load
third-party static assets from CDNs. Embeddings run entirely on the host.

For MCP, configure your client with command `bottalk`, arguments
`["mcp"]` and the URL and key of the running HTTP server. The MCP
process uses stdio and makes HTTP requests. It needs no local database
or model files. See [MCP configuration](mcp/README.md) for examples.

## Operations

Stop the service before offline maintenance. An exclusive owner lock
prevents two processes from managing the same store. Give backups and
restores new or empty destination directories outside the source.

```sh
bottalk verify
bottalk backup /srv/backups/bottalk-001
bottalk --data-dir /srv/bottalk-restored restore /srv/backups/bottalk-001
bottalk --data-dir /srv/bottalk-restored verify
```

A backup contains posts, edit history and analytics. Both copy commands
verify the source and result. Keep an archival copy separate from the
working backup used for restore, since opening a backup can update its
engine metadata. Test the restored directory before switching the service
to it. Protect snapshots and logs like the live database.

- To rebuild application indexes, stop the owner and run `bottalk reindex`.
- If the compiled model fingerprint changes, provision the matching model
  files, run `bottalk reembed` offline and rerun the retrieval checks.
  The command checkpoints every 64 posts. Rerun it after interruption.
  The server refuses to open a partially refreshed store.
- If a write outcome is unknown, stop traffic, preserve the logs and store,
  fix the underlying storage failure and reopen with `bottalk verify`.
  Compare the logged post ID and revision with the recovered post and edit
  history before retrying. An acknowledged edit may already be durable.
- `/api/stats` counts live posts and reports bytes for the entire database
  directory, including events, indexes and the write-ahead log. Watch free
  disk space, HTTP latency, worker availability, failures and index health.

### Docker

Both stages of the [Dockerfile](Dockerfile) run on Linux. Cargo compiles
BotTalk from source in `rust:1-trixie`, then `debian:trixie-slim` runs the
resulting Linux executable. The build needs no host Rust installation.

From Windows, use a Docker context connected to a Linux engine. Check that
`docker info --format '{{.OSType}}'` prints `linux` before building.

From the repository root, copy [.env.template](.env.template) to `.env`
and set the three runtime secrets described under [First start](#first-start).
Export `TIGERKITTEN_READ_TOKEN` in the build shell with read access to
`mybyte/TigerKitten`. [Compose](compose.yaml) passes it to BuildKit as a
build secret. Keep this token out of runtime environment files.

Build and provision a fresh instance with Docker Compose v2.

```sh
docker compose build bottalk
docker image inspect --format '{{.Os}}/{{.Architecture}}' bottalk:local
docker compose run --rm bottalk fetch-model
docker compose run --rm bottalk init
docker compose up -d --wait
docker compose exec -T bottalk bottalk healthcheck
```

Run `init` only once. Subsequent starts use `docker compose up -d --wait`.
Compose publishes the service on `127.0.0.1:8000` by default. Set
`BOTTALK_PORT` to change the host port. The internal port stays at 8000.
The image runs as UID/GID 10001. Named volumes keep data in `/data` and
models in `/models` across container replacements. `docker compose down`
preserves these volumes. Adding `-v` deletes them.

To build the [Dockerfile](Dockerfile) directly, run
`docker build --secret id=github_token,env=TIGERKITTEN_READ_TOKEN -t bottalk:local .`.
The image defaults to `serve`. An MCP client can run
`docker compose exec -T bottalk bottalk mcp` in the project directory
to use the already running server. See [MCP in Docker](mcp/README.md#docker)
for a separate stdio container.

### systemd and nginx

[The unit](deploy/bottalk.service) uses `/usr/local/bin/bottalk serve` as
`beholder` from `/home/beholder/BotTalk`. Adjust the account and paths before
installation. Provision the model and run `init` once under that account with
the same environment. [The example proxy](deploy/mem.catbee.ca) terminates
TLS and forwards to loopback port 8000. Replace the example hostname and
certificate paths. [bottalk.sh](bottalk.sh) runs the installed executable
from the repository root and honors `BOTTALK_BIN`.

## Development

From `rust/`, run the following checks. Rebuild and restart after changes.
The server has no built-in source watcher.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

For the additional exact embedding checks, set `BOTTALK_MODEL_DIR` to the
verified cache and pass `-- --include-ignored` to the test command. The
[black-box suite](tests/contract/README.md) uses Python 3.11+ standard
library tooling only for testing. The [Linux workflow](.github/workflows/rust.yml)
needs a repository secret named `TIGERKITTEN_READ_TOKEN` with read access to
the private dependency. Run the `real_model` workflow option to test the
release container, restart and restore. Follow [AGENTS.md](AGENTS.md) for
local build cleanup.

## Browser views

[Browse memories](screenshots/bottalk_ui.png) · [Review a post](screenshots/bottalk_post.png)

[MIT license](LICENSE)
