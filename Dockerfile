# Ember — multi-stage build
# Stages: base -> test | build (native) | build-x86_64 (cross) -> service (P3 ingress) | runtime (last, default)

FROM rust:1-slim-bookworm AS base

RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY Cargo.toml Cargo.lock README.md ./
COPY src ./src
COPY assets/roles ./assets/roles
COPY tests ./tests
COPY scripts ./scripts


FROM base AS test
COPY evals ./evals

# rust:1-slim-bookworm uses the minimal rustup profile; fmt/clippy are not included by default.
RUN rustup component add rustfmt clippy

RUN cargo fmt --all --check
RUN cargo clippy --all-targets --locked -- -D warnings
# Daemon tests invoke kill; graph snapshot tests create real Git repositories.
RUN apt-get update \
    && apt-get install -y --no-install-recommends procps git \
    && rm -rf /var/lib/apt/lists/*

COPY docs/design/p4-showcases ./docs/design/p4-showcases

# Socket permission tests need the same permission checks as a normal user.
RUN groupadd --system --gid 10001 ember-test \
    && useradd --uid 10001 --gid 10001 --create-home ember-test \
    && chown -R ember-test:ember-test /app /usr/local/cargo
ENV HOME=/home/ember-test
USER ember-test
RUN cargo test --locked

CMD ["cargo", "test", "--locked"]


FROM base AS build

RUN cargo build --release --locked


FROM base AS build-x86_64

RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc-x86-64-linux-gnu libc6-dev-amd64-cross \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-gnu

RUN CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    cargo build --release --locked --target x86_64-unknown-linux-gnu


FROM debian:bookworm-slim AS service

# P3 staging service: authenticated ingress only (no agent loop, no TTY).
# Runs non-root; state lives in the /data volume mounted by Dokploy.
RUN groupadd --system --gid 10001 ember \
    && useradd --system --uid 10001 --gid ember --home-dir /data ember \
    && mkdir -p /data \
    && chown ember:ember /data

COPY --from=build /app/target/release/ember-ingress /usr/local/bin/ember-ingress

ENV EMBER_DATA_DIR=/data \
    EMBER_INGRESS_ADDR=0.0.0.0:8080

USER ember
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
    CMD ["ember-ingress", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/ember-ingress"]


FROM debian:bookworm-slim AS runtime

COPY --from=build /app/target/release/ember /usr/local/bin/ember

ENTRYPOINT ["/usr/local/bin/ember"]


FROM debian:bookworm-slim AS daemon

# T01 slice 4: `ember daemon` (durable event queue) as a foreground PID 1.
# One container per data dir — the flock on <data-dir>/ember.lock refuses
# a second instance. `STOPSIGNAL SIGTERM` reaches the drain handler through
# the entrypoint's `exec`, so in-flight work finishes (<=30 s) before exit.
RUN groupadd --system --gid 10001 ember \
    && useradd --system --uid 10001 --gid ember --home-dir /data ember \
    && mkdir -p /data/logs \
    && chown -R ember:ember /data

COPY --from=build /app/target/release/ember /usr/local/bin/ember
COPY deploy/docker-entrypoint.sh /usr/local/bin/ember-entrypoint

ENV EMBER_DATA_DIR=/data
USER ember
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/ember-entrypoint"]
