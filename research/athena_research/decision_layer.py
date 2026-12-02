"""Decision layer — Laya (the open System-1 decision model) on our states.

Engine: `convaiinnovations/laya` — Apache 2.0, ModernBERT-large (421M),
the open Jev-class architecture: state + typed questions → calibrated
answers in ONE forward pass, zero text generation. In-process, CPU,
~200-450ms warm — the scout's 10-minute cadence doesn't blink, no GPU
window, no API, no cost (weights persist on the data volume).

Fences (unchanged from the whole stack):
  - the engine only ever answers FIXED questions with FIXED levels —
    code aggregates (the strategy lives in this file, not in the model)
    and the risk gate still decides size and veto
  - a confidence floor downgrades take → watch (abstain pattern)
  - every answer is journal-shaped and gradeable by the outcomes tracker

HONEST BASELINE: their own model card says base checkpoints are near-
chance zero-shot on typed decisions (0.362 vs majority 0.461) and ship
over-confident (raw ECE 0.466) — so zero-shot on trading states is
expected to be weak UNTIL we fine-tune + temperature-fit on our
accumulating labels (verdict outcomes, trade outcomes, walk-forward).
This module measures that honestly; it does not pretend.
"""
from __future__ import annotations

import json
import pathlib
import time

# ---- the typed question set (fixed levels = the decision-model contract)
# All `choice` primitives: their own docs warn noul has label bias (#156)
# and score is the weakest primitive — both avoided until calibrated.
MEME_QUESTIONS: dict = {
    "structure": {
        "type": "choice",
        "instructions": "Assess the market structure of this token from the dossier numbers.",
        "criteria": {
            "solid": "healthy liquidity vs volume, sensible age, clean holder distribution",
            "mixed": "adequate but unremarkable on some dimensions",
            "broken": "washed-out volume, extreme concentration, or degenerate liquidity",
        },
    },
    "momentum": {
        "type": "choice",
        "instructions": "What is the momentum state from the 24h/6h/1h price changes?",
        "criteria": {
            "building": "price rising or consolidating with volume",
            "flat": "no clear direction",
            "decaying": "price falling or volume dying",
        },
    },
    "flow": {
        "type": "choice",
        "instructions": "Is the trading flow organic?",
        "criteria": {
            "organic": "buy/sell counts consistent with reported volume, real traders",
            "mixed": "some inconsistencies",
            "wash_suspect": "volume inconsistent with trade counts or dead short-window activity",
        },
    },
    "social": {
        "type": "choice",
        "instructions": "Social evidence from the owner's own network and the trending board.",
        "criteria": {
            "corroborated": "traders he follows hold it, or strong trending rank",
            "neutral": "no social evidence either way",
            "warning": "followed traders recently exited it",
        },
    },
    "red_flags": {
        "type": "choice",
        "instructions": "Any fraud or data red flags in the dossier?",
        "criteria": {
            "none": "no red flags in the data",
            "minor": "small inconsistencies, explainable",
            "major": "clear wash-trade or rug signals",
        },
    },
    "final_action": {
        "type": "choice",
        "instructions": "Should Athena take a paper position in this token now?",
        "criteria": {
            "take": "enter a small paper position",
            "watch": "plausible but unproven — do not enter yet",
            "reject": "do not trade this token",
        },
    },
    "size_band": {
        "type": "choice",
        "instructions": "If taking, how large relative to the normal memecoin size?",
        "criteria": {
            "full": "normal size",
            "half": "half size due to uncertainty",
            "quarter": "quarter size, strong doubts",
        },
    },
}

SIZE_MAP = {"full": 0.8, "half": 0.5, "quarter": 0.25}

# exit question for open positions (shadow mode: vote only, never acts)
EXIT_QUESTIONS: dict = {
    "exit_call": {
        "type": "choice",
        "instructions": "Should Athena close this open paper position at the next bar?",
        "criteria": {
            "exit": "close now — momentum dead, risk rising, or thesis broken",
            "hold": "keep holding — structure intact, within the plan",
        },
    },
}

# world-knowledge flags that beat every model answer (code-owned fence)
HARD_FLAGS = {"impersonation", "known-scam", "rug", "wash-network",
              "malicious-contract", "honeypot"}

# World knowledge is an ASSET property, not a per-decision fact — cache
# it per mint (owner: "adding [mimo] as a requirement for how laya is
# used literally removes the efficiency and speed part of using laya").
# First touch pays the mimo call; every later vote is pure Laya speed.
WORLD_TTL_HOURS = 48.0
_WORLD_CACHE = "/app/data/copy/world_cache.json"

WORLD_SYSTEM = (
    "You are the world-knowledge reader for a memecoin/tokenized-asset "
    "trading system. Given a dossier of FACTS, return ONLY a JSON object "
    'with typed fields: {"crowd": "chasing|early|steady|dead", '
    '"narrative": "strong|weak|none", "archetype_flags": ["..."], '
    '"novelty": "routine|unusual|first-of-kind", "one_line": "<=30 words: '
    'what this token IS and what the crowd is doing, from general '
    'knowledge"}. archetype_flags = what you know from general knowledge '
    '(e.g. "impersonation", "cult-community", "fresh-launch", '
    '"known-scam", "wash-network"). NO advice, NO verdict — you read the '
    "world; code decides. If you do not recognize it, say so via novelty."
)


def world_read(dossier: dict, completion=None,
               cache_path: str | None = _WORLD_CACHE) -> dict | None:
    """mimo's world-knowledge read (System 2) as TYPED context that feeds
    Laya's state — the owner's requirement: keep general-knowledge
    reasoning, ESPECIALLY for memecoins and tokenized stocks (novel assets
    a narrow fine-tune cannot know). CACHED per mint (world knowledge is
    an asset property) so repeat decisions never wait on mimo.
    Fail-safe: a dead LLM means no context, never a broken decision."""
    mint = str(dossier.get("mint") or "")

    # cache hit (fresh) → zero mimo calls, pure Laya speed
    if cache_path and mint:
        try:
            blob = json.loads(pathlib.Path(cache_path).read_text())
            hit = blob.get(mint)
            if hit and time.time() - float(hit.get("ts", 0)) < WORLD_TTL_HOURS * 3600:
                return hit.get("read")
        except Exception:  # noqa: BLE001 — missing/corrupt cache → fetch
            pass

    try:
        if completion is None:
            from . import reflect
            completion = reflect.chat_completion
        raw = completion(WORLD_SYSTEM,
                         json.dumps(render_state(dossier), default=str),
                         0.2)
        from .agent import extract_json
        obj = extract_json(raw)
        crowd = str(obj.get("crowd", "steady")).lower()
        narrative = str(obj.get("narrative", "none")).lower()
        novelty = str(obj.get("novelty", "routine")).lower()
        flags_raw = obj.get("archetype_flags")
        flags = ([str(f).lower() for f in flags_raw][:8]
                 if isinstance(flags_raw, list) else [])
        one_line = str(obj.get("one_line", ""))[:300]
        if crowd not in ("chasing", "early", "steady", "dead"):
            crowd = "steady"
        if narrative not in ("strong", "weak", "none"):
            narrative = "none"
        if novelty not in ("routine", "unusual", "first-of-kind"):
            novelty = "routine"
        read = {"crowd": crowd, "narrative": narrative,
                "novelty": novelty, "archetype_flags": flags,
                "one_line": one_line}
    except Exception:  # noqa: BLE001
        return None

    # cache write (best-effort; never fails the decision)
    if cache_path and mint:
        try:
            p = pathlib.Path(cache_path)
            p.parent.mkdir(parents=True, exist_ok=True)
            blob = {}
            if p.exists():
                try:
                    blob = json.loads(p.read_text())
                except Exception:  # noqa: BLE001
                    blob = {}
            blob[mint] = {"ts": time.time(), "read": read}
            p.write_text(json.dumps(blob, default=str))
        except Exception:  # noqa: BLE001
            pass
    return read


def assess_shadow(dossier: dict, min_conf: float = 0.55, agent=None,
                  world_completion=None) -> dict:
    """Laya's parallel vote — WITH mimo's world-knowledge read folded
    into the state (the hybrid the owner wants: System-2 knowledge feeds
    System-1 judgment; code keeps the fences). SHADOW: journaled, never
    acts; an error record if anything fails (never breaks the hunt)."""
    try:
        world = world_read(dossier, completion=world_completion)
        state = render_state(dossier)
        if world:
            state = {**state, "world_read": world}
        res = ask(state, agent=agent)
        v = verdict_from(res["answers"], min_conf=min_conf)
        v["engine"] = "laya-onnx"
        v["ms"] = res["ms"]
        if world:
            v["world"] = world
            # fence: hard world-knowledge flags beat every model answer
            hard = [f for f in world["archetype_flags"] if f in HARD_FLAGS]
            if hard:
                v["verdict"] = "reject"
                v["size_mult"] = 0.0
                v["reasons"].insert(0, f"world: hard flag {','.join(hard)}")
            # fence: a chasing crowd caps take at watch (late entry)
            elif world["crowd"] == "chasing" and v["verdict"] == "take":
                v["verdict"] = "watch"
                v["size_mult"] = 0.0
                v["reasons"].insert(0,
                                    "world: crowd is chasing — capped at watch")
        return v
    except Exception as e:  # noqa: BLE001
        return {"engine": "laya-onnx", "error": str(e)[:200]}


def exit_shadow(state: dict, agent=None) -> dict:
    """Laya's exit vote for one open position state (shadow only)."""
    try:
        res = ask(state, questions=EXIT_QUESTIONS, agent=agent)
        label, conf = _extract(res["answers"].get("exit_call"))
        return {
            "call": label if label in ("exit", "hold") else "hold",
            "confidence": round(conf, 4),
            "ms": res["ms"],
            "engine": "laya-onnx",
        }
    except Exception as e:  # noqa: BLE001
        return {"engine": "laya-onnx", "error": str(e)[:200]}


def render_state(dossier: dict) -> dict:
    """Compact decision state — only what the questions ask about.

    The full dossier (rules_in_effect, raw safety dumps, per-rule values)
    bloated the sequence to ~1k tokens; a 421M fp32 encoder genuinely
    costs ~10-15s CPU at that length (their193-464ms spec is for short
    tickets). Scalars + statuses only — the fences live in code anyway.
    """
    safety = dossier.get("safety") or {}
    checks = {k: (v or {}).get("status")
              for k, v in (safety.get("checks") or {}).items()}
    return {
        "symbol": dossier.get("symbol"),
        "liquidity_usd": dossier.get("liquidity_usd"),
        "vol24_usd": dossier.get("vol24_usd"),
        "vol_over_liq": dossier.get("vol_over_liq"),
        "age_hours": dossier.get("age_hours"),
        "chg_h24_pct": dossier.get("chg_h24_pct"),
        "chg_h1_pct": dossier.get("chg_h1_pct"),
        "buy_sell_ratio": dossier.get("buy_sell_ratio"),
        "traders24": dossier.get("traders24"),
        "safety_verdict": safety.get("verdict"),
        "safety_failures": (safety.get("failures") or [])[:6],
        "safety_checks": checks,
        "social": dossier.get("social"),
        "data_gaps": dossier.get("data_gaps"),
    }

_agent = None


def _get_agent():
    """Load ONNX first (fp32 graph exported + verified against PyTorch by
    the official exporter — INT8 was written too but FAILED their own
    batch-3 verifier, so it is not used), eager as the fallback. Weights
    persist on the data volume; USE_TF guards a documented import hang."""
    global _agent
    if _agent is None:
        import os
        os.environ.setdefault("USE_TF", "0")   # documented import-hang guard
        import laya

        onnx = pathlib.Path("/app/data/laya.onnx")
        if onnx.exists() and onnx.with_suffix(".onnx.data").exists():
            try:
                _agent = laya.load("convaiinnovations/laya",
                                   backend="onnx", onnx_path=str(onnx))
                return _agent
            except Exception as e:  # noqa: BLE001 — fall back, never fail
                print(f"laya onnx backend unavailable ({e}); eager fallback")
        _agent = laya.load("convaiinnovations/laya")
    return _agent


def _extract(ans) -> tuple[str, float]:
    """Schema-tolerant read of one Laya answer → (label, confidence)."""
    if not isinstance(ans, dict):
        return str(ans), 0.0
    label = ans.get("choice")
    if label is None:
        label = ans.get("score", ans.get("noul", "?"))
    conf = ans.get("answer_confidence")
    if conf is None:
        conf = ans.get("confidence")
    if conf is None:
        probs = ans.get("probabilities") or ans.get("probs") or {}
        conf = max(probs.values()) if isinstance(probs, dict) and probs else 0.0
    try:
        return str(label), float(conf)
    except (TypeError, ValueError):
        return str(label), 0.0


def ask(state, questions: dict | None = None, agent=None) -> dict:
    """One forward pass → all answers. Returns raw Laya shape + latency."""
    agent = agent or _get_agent()
    t0 = time.perf_counter()
    res = agent.predict(state, questions or MEME_QUESTIONS)
    ms = (time.perf_counter() - t0) * 1000.0
    return {"answers": res.get("answers", {}),
            "routing": res.get("routing", {}),
            "ms": round(ms, 1)}


def verdict_from(answers: dict, min_conf: float = 0.55) -> dict:
    """Code-side aggregation — THE STRATEGY LIVES HERE, not in the model:
    final_action argmax → verdict; red-flag FENCES override the model's
    own answer (observed live: "red_flags: major (44%)" next to
    "final_action: take (56%)" — the model contradicts itself, so code
    decides); confidence floor downgrades take → watch (abstain pattern);
    size_band → size_mult; reasons are the typed answers themselves
    (nothing to hallucinate)."""
    label, conf = _extract(answers.get("final_action"))
    flags, _ = _extract(answers.get("red_flags"))
    verdict = label if label in ("take", "watch", "reject") else "watch"
    # fence 1: red flags beat the model's opinion, always
    if flags == "major":
        verdict = "reject"
    elif flags == "minor" and verdict == "take":
        verdict = "watch"
    # fence 2: confidence floor (the abstain pattern)
    if verdict == "take" and conf < min_conf:
        verdict = "watch"
    size_label, _ = _extract(answers.get("size_band"))
    size_mult = SIZE_MAP.get(size_label, 0.4) if verdict == "take" else 0.0
    reasons = []
    for q, a in answers.items():
        lab, cf = _extract(a)
        reasons.append(f"{q}: {lab} ({cf:.0%})")
    return {
        "verdict": verdict,
        "conviction": int(round(conf * 100)),
        "size_mult": round(size_mult, 2),
        "reasons": reasons,
    }


def combine(laya: dict, mimo: dict | None, min_conf: float = 0.55) -> dict:
    """THE PRODUCTION ENSEMBLE POLICY — registered, code-owned (owner:
    "build that"). Merges the two voters conservatively; shadow-recorded
    until the paired data earns the live flip. Pure function, zero cost.

    Rules:
      R1  reject dominates — either side says reject → reject
      R2  take needs BOTH votes (mimo absent → never a take)
      R3  everything else → watch (disagreement is not conviction)
      R4  conviction = the weaker voice (min)
      R5  size_mult = the smaller ask (never grows)
      R6  confidence floor: combined conviction < floor → watch
    """
    lv = laya.get("verdict") or "watch"
    mv = (mimo or {}).get("verdict")
    lc = int(laya.get("conviction") or 0)
    mc = int((mimo or {}).get("conviction") or 0)
    ls = float(laya.get("size_mult") or 0.0)
    ms = float((mimo or {}).get("size_mult") or 0.0)
    reasons = [f"ens-laya: {r}" for r in (laya.get("reasons") or [])[:3]]
    if mimo:
        reasons.append(f"ens-mimo: {mv} ({mc})")

    if lv == "reject" or mv == "reject":
        verdict = "reject"
    elif lv == "take" and mv == "take":
        verdict = "take"
    else:
        verdict = "watch"
    conviction = min(lc, mc) if mimo else lc
    # conviction is 0-100 (the voters' scale); the floor arrives as 0-1
    if verdict == "take" and conviction < min_conf * 100:
        verdict = "watch"
    size_mult = round(min(ls, ms), 2) if verdict == "take" else 0.0
    return {
        "verdict": verdict,
        "conviction": conviction,
        "size_mult": size_mult,
        "reasons": reasons or ["ens: no reasons"],
    }


def run_smoke() -> int:
    """Ask Laya the REAL question on the NEWEST real dossier from the
    scout ledger — proves the whole layer end-to-end, honestly timed."""
    import resource

    cand = pathlib.Path("/app/data/copy/candidates.jsonl")
    if not cand.exists():
        print("no candidates.jsonl yet — run a scout pass first")
        return 1
    rows = []
    for line in cand.read_text().splitlines():
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    # prefer the newest row with a full dossier (safety-passed candidates)
    chosen = None
    for r in reversed(rows):
        d = r.get("dossier")
        if isinstance(d, dict) and d.get("safety"):
            chosen = r
            break
    if chosen is None:
        for r in reversed(rows):
            if isinstance(r.get("dossier"), dict):
                chosen = r
                break
    if chosen is None:
        print("no dossier rows yet")
        return 1
    dossier = chosen["dossier"]
    state = render_state(dossier)
    print(f"state: {chosen.get('symbol')} ({chosen.get('mint', '')[:12]}…) "
          f"· status {chosen.get('status')} · "
          f"{len(json.dumps(state))} chars compact state")

    t0 = time.perf_counter()
    agent = _get_agent()
    load_ms = (time.perf_counter() - t0) * 1000.0
    print(f"cold load: {load_ms:.0f} ms · agent: {type(agent).__name__}")

    first = ask(state, agent=agent)      # first call (may include warmup)
    second = ask(state, agent=agent)     # warm latency
    print(f"latency: first {first['ms']} ms · warm {second['ms']} ms")
    print(f"routing: {second.get('routing')}")

    answers = second["answers"]
    for q, a in answers.items():
        lab, cf = _extract(a)
        print(f"  {q:14s} → {lab:10s} ({cf:.0%})")
    v = verdict_from(answers)
    print(f"AGGREGATED (code): verdict={v['verdict']} conviction="
          f"{v['conviction']} size_mult={v['size_mult']}")
    for r in v["reasons"]:
        print(f"  · {r}")

    rss_mb = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024.0
    print(f"peak RSS: {rss_mb:.0f} MB")

    # register in the trial ledger — the Model roster reads producers.yaml
    # ∪ ledger, so Laya becomes a listed model with a real trial
    try:
        from . import ledger
        conn = ledger.connect(ledger.data_dir() / "ledger.db")
        ledger.add(
            "laya",
            {"engine": type(agent).__name__,
             "checkpoint": "convaiinnovations/laya",
             "questions": list(MEME_QUESTIONS),
             "state_chars": len(json.dumps(state))},
            (str(chosen.get("ts_unix", 0)), str(int(time.time()))),
            n=1,
            metrics={"warm_ms": second["ms"],
                     "conviction": v["conviction"],
                     "size_mult": v["size_mult"]},
            status="ok", conn=conn)
        conn.close()
        print("registered trial: laya (roster will list it)")
    except Exception as e:  # noqa: BLE001 — registration never fails the run
        print(f"ledger registration skipped ({str(e)[:80]})")
    return 0
