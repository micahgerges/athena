"""API-key resolution for the athena stack.

Order — the Settings store is the OVERRIDE layer (a key entered in the
UI must actually take effect; Clear falls back to env):
  1. data/api_keys.json     (written by the dashboard's Settings page)
  2. process env            (compose env_file at container start)
  3. /app/.env              (the read-only root env mount)

Never logs values; callers decide what to expose.
"""
from __future__ import annotations

import json
import os
import pathlib


def _settings_file() -> pathlib.Path:
    return pathlib.Path(
        os.environ.get("ATHENA_KEYS_FILE", "/app/data/api_keys.json"))


def key(name: str) -> str:
    try:
        data = json.loads(_settings_file().read_text())
        v = str(data.get(name, "") or "")
        if v:
            return v
    except Exception:  # noqa: BLE001 — absent/corrupt store = not set there
        pass
    v = os.environ.get(name, "")
    if v:
        return v
    p = pathlib.Path("/app/.env")
    if p.exists():
        for line in p.read_text().splitlines():
            if line.startswith(name + "="):
                v = line.split("=", 1)[1].strip()
                if v:
                    return v
    return ""
