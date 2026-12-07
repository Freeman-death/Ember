# Ember — multi-stage build
# Stages: base -> test | build (native) | build-x86_64 (cross) -> runtime (last, default)

FROM rust:1-slim-bookworm AS base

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


FROM debian:bookworm-slim AS runtime

COPY --from=build /app/target/release/ember /usr/local/bin/ember

ENTRYPOINT ["/usr/local/bin/ember"]
