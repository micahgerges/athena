# Athena research sidecar — data plane + baselines + model benches.
# Reproducible, self-hosted. CPU torch by default; GPU windows via:
#   ATHENA_TORCH_INDEX=cu124 docker compose build research   (2.5GB, one-time)
# co-residency with DI's llama-server is NOT possible (771MB VRAM free) —
# time-slice instead, see research/README.md § GPU.
FROM python:3.12-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends git libgomp1 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# 1) torch FIRST from the chosen index — chronos must not drag CUDA in when
#    we want CPU (and vice versa when the arg flips).
ARG TORCH_INDEX=https://download.pytorch.org/whl/cpu
RUN pip install --no-cache-dir torch --index-url ${TORCH_INDEX}

# 2) everything else (chronos sees torch already installed)
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt

# 3) Kronos (MIT) pinned to a shallow clone; we apply the eval-mode fix in
#    code (issue #415) rather than patching their tree.
RUN git clone --depth 1 https://github.com/shiyu-coder/Kronos.git /opt/kronos
ENV PYTHONPATH=/opt/kronos
# Weights land in the mounted state dir so `--rm` containers keep them:
ENV HF_HOME=/app/models/hf

COPY athena_research ./athena_research

CMD ["python", "-m", "athena_research", "--help"]
