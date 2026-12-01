# Athena — ONE image, ONE service: Rust daemon + Python research runtime.
#
# Stage 1: Rust build
FROM rust:1-slim AS rust
WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates
# Cap parallelism: the host is memory-tight (22 GB shared with ZFS ARC etc.)
RUN cargo build --release --workspace -j 2

# Stage 2: runtime = python + the daemon binary side by side
FROM python:3.12-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends git libgomp1 ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# torch FIRST from the chosen index (cpu default; ATHENA_TORCH_INDEX=cu124
# env at build time for GPU windows) so chronos can't drag CUDA in unexpectedly
ARG TORCH_INDEX=https://download.pytorch.org/whl/cpu
RUN pip install --no-cache-dir torch --index-url ${TORCH_INDEX}

COPY research/requirements.txt /tmp/requirements.txt
RUN pip install --no-cache-dir -r /tmp/requirements.txt

# Kronos (MIT) cloned; we apply the eval-mode fix in code (upstream #415)
RUN git clone --depth 1 https://github.com/shiyu-coder/Kronos.git /opt/kronos
ENV PYTHONPATH=/opt/kronos
# HF cache lives on the DATA VOLUME: model weights (Kronos, Laya's
# ~808MB checkpoint) must survive container recreates
ENV HF_HOME=/app/data/hf
# documented guard: transformers probing TF can hang model construction
ENV USE_TF=0
# CPU inference lanes: torch/oneDNN saw only half the box by default
ENV OMP_NUM_THREADS=12
ENV MKL_NUM_THREADS=12

COPY --from=rust /src/target/release/athena /usr/local/bin/athena
COPY research/athena_research /app/athena_research
# TradingView Advanced Charts runtime (README-only until the owner's
# access request lands the licensed files — see vendor/charting_library/)
COPY crates/athena-daemon/vendor/charting_library /app/charting_library

WORKDIR /app
# Healthcheck = the heartbeat must be alive. A dead bot emits no bad numbers.
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
    CMD athena status >/dev/null 2>&1 || exit 1
ENTRYPOINT ["athena"]
CMD ["--help"]
