"""Reflection loop v1 — the LLM reads the journal, never the wallet.

DESIGN §8, one direction: the model gets a BOUNDED digest of trials,
reports, and rules, and may return (a) a structured post-mortem, (b)
distilled rules (≤10, persisted with reinforcement counts), (c) hypotheses
with concrete trial specs. It may NEVER write code, config, or promote
anything; hypotheses are persisted as `proposed` — testing them happens
only through the normal registered commands. Every LLM call (prompt +
response) is persisted under data/memory/ for audit.
"""
from __future__ import annotations

import datetime as dt
import json
import os
import pathlib
import re

from . import ledger

RULES_CAP = 10


def _cfg_dir() -> pathlib.Path:
    return pathlib.Path(os.environ.get("CONFIG_DIR", "/app/config"))


def _load_roster(config_dir: pathlib.Path) -> list[dict]:
    try:
        import yaml  # pyyaml ships with the image

        raw = (config_dir / "producers.yaml").read_text()
        return yaml.safe_load(raw).get("producers", [])
    except Exception:
        return []


def _newest_report(data_dir: pathlib.Path, prefix: str) -> pathlib.Path | None:
    d = data_dir / "bench"
    if not d.exists():
        return None
    files = sorted(d.glob(f"{prefix}-*.md"))
    return files[-1] if files else None


def _summary_lines(path: pathlib.Path, patterns: tuple[str, ...], cap: int = 120) -> str:
    out = []
    for line in path.read_text().splitlines():
        if any(re.match(p, line) for p in patterns):
            out.append(line)
        if len(out) >= cap:
            break
    return "\n".join(out)


def build_digest(data_dir: pathlib.Path, max_recent: int = 40) -> str:
    parts = ["# Athena journal digest (auto-built, bounded — no secrets)"]

    roster = _load_roster(_cfg_dir())
    if roster:
        parts.append("\n## Model roster")
        for p in roster:
            parts.append(f"- {p.get('id')} [{p.get('status')}] ({p.get('role')}): {p.get('purpose')}")

    conn = ledger.connect(data_dir / "ledger.db")
    parts.append("\n## Trial statistics (from ledger)")
    rows = conn.execute(
        "SELECT producer, COUNT(*), SUM(status='ok'), SUM(status='failed') FROM runs GROUP BY producer"
    ).fetchall()
    for prod, n, ok, failed in rows:
        parts.append(f"- {prod}: {n} runs ({ok} ok, {failed} failed)")
    parts.append("\n## Most recent trials")
    for r in ledger.tail(max_recent, conn=conn):
        met = r.get("metrics") or ""
        parts.append(
            f"- {r['ts']} {r['producer']} {r['status']} "
            + (f"exp={_jget(met, 'exp_rtt30')} dsr={_jget(met, 'dsr')} " if r.get("status") == "ok" else "")
            + f"params={r['params'][:140]}"
        )
    conn.close()

    for prefix, pats in (
        ("sweep", (r"^\*\*combos", r"^\*\*positive", r"^- \*\*")),
        ("walkforward", (r"^## ", r"^\*\*windows positive", r"^\*\*POOLED")),
        ("report", (r"^\| ", r"^# Athena")),
    ):
        f = _newest_report(data_dir, prefix)
        if f:
            parts.append(f"\n## Latest {prefix}: {f.name}")
            parts.append(_summary_lines(f, pats))

    # grade the JUDGE: forward returns of every recent verdict class
    from . import outcome
    verdict_sec = outcome.digest_section(data_dir)
    if verdict_sec:
        parts.append(verdict_sec)

    rules_path = data_dir / "memory" / "rules.json"
    if rules_path.exists():
        parts.append("\n## Distilled rules (active)")
        for rule in json.loads(rules_path.read_text())[:RULES_CAP]:
            parts.append(f"- ({rule.get('times_reinforced', 1)}×) {rule.get('rule')}")

    hyp_path = data_dir / "memory" / "hypotheses.jsonl"
    if hyp_path.exists():
        hyps = [json.loads(x) for x in hyp_path.read_text().splitlines() if x.strip()]
        parts.append(f"\n## Open hypotheses: {len(hyps)} proposed (none auto-tested)")
        for h in hyps[-5:]:
            parts.append(f"- [{h.get('status')}] {h.get('id')}: {h.get('statement')}")

    text = "\n".join(parts)
    return text[:24000]  # hard bound on digest size


def _jget(metrics_json: str, key: str):
    try:
        v = json.loads(metrics_json).get(key)
        return round(v, 6) if isinstance(v, float) else v
    except Exception:
        return None


SYSTEM_PROMPT = """You are Athena's reflection engine for a crypto trading research harness.
You receive a bounded journal digest: trial statistics, backtest/walk-forward reports, verdict outcomes (forward returns of take/watch/reject/safety classes — grade the judge), distilled rules, and open hypotheses.

Respond with JSON ONLY, exactly this shape:
{
  "post_mortem": "<150-300 words: what the evidence says worked, what failed, and the single most important insight>",
  "rules": [{"rule": "<imperative, testable, <=15 words>", "rationale": "<one sentence>"}],
  "hypotheses": [{"id": "<kebab-case>", "statement": "<falsifiable claim>", "rationale": "<why the digest suggests it>", "trial": "<exact CLI command using athena_research subcommands>"}]
}

HARD CONSTRAINTS:
- rules: at most 5 per call, each must be already supported by digest evidence.
- hypotheses: at most 3; each trial command must use existing subcommands only (bench, sweep, walkforward, pbo, readiness, download, outcomes, ledger) with concrete params.
- You may NOT propose code changes, config edits, risk-limit changes, or promotion of any strategy to real money.
- If the evidence is weak, say so in the post_mortem and propose fewer hypotheses.
- Do NOT propose re-running a trial whose parameters are already in the digest
  (identical params = identical result); propose NEW parameter combinations.
- Exact CLI signatures (use only these flags):
  bench   --pair P --producers a,b --stride N --horizon N --oos F --source binance|kraken
  sweep   --pair P --producers a,b --horizons 12,24,48 --thresholds 0,0.5,1
  walkforward --pair P --producers a,b --horizon N --thresholds 0,1.0 --windows 12 --gates none,sma200,sma100
  pbo / readiness / ledger --tail N / outcomes --hours 48 / download --pair P --since YYYY-MM-DD
- Output raw JSON only — no markdown fences, no commentary."""


def parse_response(text: str) -> dict:
    """Lenient JSON extraction: strip fences, take the outermost object."""
    t = text.strip()
    t = re.sub(r"^```(?:json)?\s*|\s*```$", "", t, flags=re.S)
    start, end = t.find("{"), t.rfind("}")
    if start == -1 or end <= start:
        raise ValueError("no JSON object in LLM response")
    obj = json.loads(t[start : end + 1])
    for key in ("post_mortem", "rules", "hypotheses"):
        if key not in obj:
            raise ValueError(f"LLM response missing '{key}'")
    if not isinstance(obj["rules"], list) or not isinstance(obj["hypotheses"], list):
        raise ValueError("rules/hypotheses must be lists")
    return obj


def llm_env() -> tuple[str, str, str]:
    """(base, key, model) from env with root-.env fallback — shared by every
    LLM caller in the harness (reflection, scout agent, chat daemon)."""
    env = os.environ
    base = env.get("LLM_BASE_URL", "")
    key = env.get("LLM_KEY", "")
    model = env.get("LLM_MODEL", "")
    if not (base and key and model):
        # fall back to reading root .env directly (compose env_file absent)
        for line in pathlib.Path("/app/.env").read_text().splitlines() if pathlib.Path("/app/.env").exists() else []:
            if "=" not in line or line.startswith("#"):
                continue
            k, _, v = line.partition("=")
            env.setdefault(k.strip(), v.strip())
        base, key, model = env.get("LLM_BASE_URL", ""), env.get("LLM_KEY", ""), env.get("LLM_MODEL", "")
    return base, key, model


def chat_completion(system: str, user: str, temperature: float = 0.4,
                    history: list[dict] | None = None) -> str:
    """One-shot OpenAI-compatible chat completion (no tools). `history` is an
    optional list of prior {role, content} messages prepended after system."""
    import requests

    base, key, model = llm_env()
    if not (base and key and model):
        raise RuntimeError("LLM not configured: LLM_BASE_URL / _KEY / _MODEL missing")
    messages = [{"role": "system", "content": system}]
    if history:
        messages.extend(history)
    messages.append({"role": "user", "content": user})
    resp = requests.post(
        f"{base.rstrip('/')}/chat/completions",
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
        json={"model": model, "temperature": temperature, "messages": messages},
        timeout=180,
    )
    if resp.status_code >= 400:
        raise RuntimeError(f"HTTP {resp.status_code}: {resp.text[:300]}")
    content = resp.json()["choices"][0]["message"]["content"] or ""
    if not content:
        raise RuntimeError("empty LLM reply")
    return content


def llm_call(digest: str) -> tuple[dict, str]:
    """OpenAI-compatible chat call. Returns (parsed, raw_text)."""
    history: list[dict] = []
    last_err = None
    for _ in range(2):
        try:
            content = chat_completion(SYSTEM_PROMPT, digest, 0.4, history=history)
            return parse_response(content), content
        except Exception as e:
            last_err = str(e)[:400]
            history.append({"role": "user",
                            "content": f"Your previous reply failed validation ({last_err}). Output raw JSON only, exactly the required shape."})
    raise RuntimeError(f"LLM failed twice: {last_err}")


def merge_rules(existing: list[dict], proposed: list[dict], now: str) -> list[dict]:
    """Reinforce repeats, add new, cap at RULES_CAP by reinforcement count."""
    def norm(s: str) -> str:
        return re.sub(r"\W+", "", s.lower())[:80]

    by_key = {norm(r.get("rule", "")): dict(r) for r in existing}
    for p in proposed:
        key = norm(p.get("rule", ""))
        if not key:
            continue
        if key in by_key:
            by_key[key]["times_reinforced"] = by_key[key].get("times_reinforced", 1) + 1
            by_key[key]["last_seen"] = now
        else:
            by_key[key] = {
                "rule": p.get("rule", "")[:160],
                "rationale": p.get("rationale", "")[:400],
                "times_reinforced": 1,
                "first_seen": now,
                "last_seen": now,
            }
    merged = sorted(by_key.values(), key=lambda r: -r.get("times_reinforced", 1))
    return merged[:RULES_CAP]


def run(digest_only: bool = False) -> int:
    data_dir = pathlib.Path(os.environ.get("DATA_DIR", "/app/data"))
    digest = build_digest(data_dir)
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    mem = data_dir / "memory"
    (mem / "reflections").mkdir(parents=True, exist_ok=True)

    if digest_only:
        print(digest)
        return 0

    try:
        parsed, raw = llm_call(digest)
    except Exception as e:
        # fail toward silence + evidence: persist the digest, nothing else
        fail_path = mem / "reflections" / f"{stamp}-digest.md"
        fail_path.write_text(digest)
        print(f"reflection FAILED ({e}); digest saved to {fail_path}")
        return 1

    now = dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")
    record = {
        "ts": now,
        "model": os.environ.get("LLM_MODEL", ""),
        "digest_chars": len(digest),
        "post_mortem": parsed["post_mortem"],
        "rules_proposed": parsed["rules"],
        "hypotheses_proposed": parsed["hypotheses"],
        "raw": raw,
    }
    (mem / "reflections" / f"{stamp}.json").write_text(json.dumps(record, indent=2))

    rules_path = mem / "rules.json"
    existing = json.loads(rules_path.read_text()) if rules_path.exists() else []
    rules_path.write_text(json.dumps(merge_rules(existing, parsed["rules"], now), indent=2))

    hyp_path = mem / "hypotheses.jsonl"
    with hyp_path.open("a") as f:
        for h in parsed["hypotheses"]:
            f.write(json.dumps({"proposed_at": now, "status": "proposed", **h}) + "\n")

    print("=== POST-MORTEM ===")
    print(parsed["post_mortem"])
    print(f"\nrules active: {len(json.loads(rules_path.read_text()))}")
    print(f"hypotheses registered: {len(parsed['hypotheses'])} (proposed — not tested)")
    print(f"artifact: memory/reflections/{stamp}.json")
    return 0
