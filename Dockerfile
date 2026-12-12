# syntax=docker/dockerfile:1
# docker build --secret id=github_token,env=GITHUB_TOKEN -t bottalk .
FROM rust:1-trixie AS build
WORKDIR /build
COPY rust/ ./

# Give only the fetch step a read-only token scoped to TigerKitten's URL.
# Cargo uses Git's CLI here so the credentials never appear in a remote URL.
RUN --mount=type=secret,id=github_token \
    set -eu; \
    if [ -s /run/secrets/github_token ]; then \
        auth="$(printf 'x-access-token:%s' "$(cat /run/secrets/github_token)" | base64 -w0)"; \
        export GIT_CONFIG_COUNT=1 \
               GIT_CONFIG_KEY_0=http.https://github.com/mybyte/TigerKitten.extraHeader \
               GIT_CONFIG_VALUE_0="Authorization: Basic $auth"; \
    fi; \
    GIT_TERMINAL_PROMPT=0 CARGO_NET_GIT_FETCH_WITH_CLI=true cargo fetch --locked

# The ONNX Runtime build script fetches and verifies its native static library.
RUN cargo build --locked --release --workspace --bins

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libstdc++6 libgomp1 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 bottalk \
    && useradd --uid 10001 --gid bottalk --home-dir /app --no-create-home --shell /usr/sbin/nologin bottalk \
    && install -d -o bottalk -g bottalk -m 0700 /data /models
WORKDIR /app
COPY --from=build /build/target/release/bottalk /build/target/release/bottalk-mcp /usr/local/bin/
USER 10001:10001
ENV BOTTALK_HOST=0.0.0.0 BOTTALK_PORT=8000 BOTTALK_DATA_DIR=/data BOTTALK_MODEL_DIR=/models
VOLUME ["/data", "/models"]
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s \
    CMD ["/usr/local/bin/bottalk", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/bottalk"]
CMD ["serve"]
