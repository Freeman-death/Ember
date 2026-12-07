# Ember — multi-stage build
# Stages: base -> test | build (native) | build-x86_64 (cross) -> service (P3 ingress) | runtime (last, default)

FROM rust:1-slim AS base

RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY Cargo.toml Cargo.lock README.md ./
COPY src ./src
COPY tests ./tests
COPY scripts ./scripts


FROM base AS test

# rust:1-slim uses the minimal rustup profile; fmt/clippy are not included by default.
RUN rustup component add rustfmt clippy

RUN cargo fmt --all --check
RUN cargo clippy --all-targets --locked -- -D warnings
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
