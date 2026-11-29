# Athena — multi-stage build: Rust toolchain never reaches the runtime image.
FROM rust:1-slim AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates
# Cap parallelism: the host is memory-tight (22 GB shared with ZFS ARC etc.)
RUN cargo build --release --workspace -j 2

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/athena /usr/local/bin/athena
WORKDIR /app
# Healthcheck = the heartbeat must be alive. A dead bot emits no bad numbers.
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
    CMD athena status >/dev/null 2>&1 || exit 1
ENTRYPOINT ["athena"]
CMD ["--help"]
