"""Decision model — a trained POLICY: state → P(action-worthwhile).

Not a price predictor and not a prose LLM: the ML sense of the word
(owner: "the type of AI in terms of machine learning"). At every bar the
model answers one typed question — *is entering here worth its round-trip
cost?* — with a calibrated probability, and code decides on a registered
threshold. That is the System-1 layer; the LLM stays System 2 (strategy,
review, novelty).

LABELS ARE UTILITY-BASED, not price-direction: y=1 iff the long action
over `HORIZON` clears `COST` in net terms — the decision the gate would
actually face.

Discipline (same as every other trial here):
- features are strictly ex-ante (rolling windows end at i — proven by a
  no-lookahead test in selftest)
- temporal split train/cal/test (never shuffled), isotonic calibration
  on the held-out fold, evaluation on the untouched tail
- registered threshold TAU — declared here, never tuned per run
- every run registers in the trial ledger with Brier/ECE/AUC + decision
  quality vs always-enter baseline; an honest null edge is reported as one
- Phase 1 = offline truth. `predict()` is the Phase-2 live interface
  (the scout loop wires in after these numbers look like something.
"""
from __future__ import annotations

import json
import math
import pathlib

import numpy as np
import pandas as pd

# ---- registered design (declared once; changing = a new trial) ----
HORIZON = 12           # bars held (hourly → 12h, same as the majors lane)
COST = 0.0030          # 30bps round-trip (fee 10 + slip 5, ×2 sides)
TAU = 0.62             # calibrated-P threshold to act (abstain below)
SPLIT = (0.70, 0.10, 0.20)   # train / calibrate / test — temporal
LGBM_PARAMS = dict(
    n_estimators=200, learning_rate=0.05, num_leaves=31,
    min_child_samples=100, subsample=0.9, colsample_bytree=0.9,
    random_state=7, verbose=-1,
)

# publication lag (days) — survey data must not leak the future: CPI for
# month M is published ≈M+40d. Market/published-in-advance series need
# NO lag: US10Y is a traded yield (known same day), the policy rate is
# announced (known same day), calendar events are published weeks ahead.
LAG_DAYS = {"US.core_inflation_rate": 40}


def load_regime(data_dir) -> "pd.DataFrame | None":
    """Daily regime features from `lse --regime` (parquet), sorted, with
    publication lags applied. None when the file is absent (the base
    variant then runs alone — never a crash)."""
    path = data_dir / "market" / "lse_regime.parquet"
    if not path.exists():
        return None
    try:
        reg = pd.read_parquet(path)
        if "date" not in reg.columns or reg.empty:
            return None
        reg = reg.sort_values("date").reset_index(drop=True)
        return reg
    except Exception:  # noqa: BLE001 — corrupt file → honest absence
        return None


def features(close: pd.Series, volume: pd.Series,
             regime: "pd.DataFrame | None" = None) -> pd.DataFrame:
    """Ex-ante features: every window ENDS at i (no lookahead).
    `regime` = daily LSE features (rates/CPI/yields/calendar) joined by
    the bar's UTC date — with publication lags already applied, so a
    survey value can never be newer than it really is."""
    x = pd.DataFrame(index=close.index)
    ret1 = close.pct_change()
    x["ret_1h"] = ret1
    x["ret_12h"] = close.pct_change(12)
    mom20 = close / close.shift(20) - 1.0
    vol24 = ret1.rolling(24).std()
    x["mom20_z"] = mom20 / vol24.replace(0.0, np.nan)
    x["ewma12"] = ret1.ewm(alpha=0.06).mean()
    x["vol_expand"] = ret1.rolling(12).std() / ret1.rolling(96).std()
    x["dist_sma200"] = close / close.rolling(200).mean() - 1.0
    lo, hi = close.rolling(48).min(), close.rolling(48).max()
    x["range_pos"] = (close - lo) / (hi - lo)
    if isinstance(close.index, pd.DatetimeIndex):
        hr = close.index.hour.astype(float)
        x["hour_sin"] = np.sin(2 * np.pi * hr / 24.0)
        x["hour_cos"] = np.cos(2 * np.pi * hr / 24.0)
    vma = volume.rolling(48).mean()
    x["vol_ratio"] = volume.replace(0.0, np.nan) / vma
    if regime is not None and len(regime):
        # publication lag applied HERE — at the single point where data
        # enters the model — so no caller can accidentally skip it
        reg = regime.copy().sort_values("date").reset_index(drop=True)
        for col, lag in LAG_DAYS.items():
            if col in reg.columns and lag > 0:
                reg[col] = reg[col].shift(lag)   # daily rows → shift = days
        day = close.index.strftime("%Y-%m-%d")
        reg = reg.set_index(reg["date"].astype(str))
        joined = reg.reindex(day)              # bar date → that day's row
        for col in reg.columns:
            if col != "date":
                x[f"r_{col}"] = joined[col].to_numpy()
    return x


def labels(close: pd.Series, horizon: int = HORIZON, cost: float = COST):
    """y=1 iff a long entered at i clears `cost` by the horizon close."""
    fwd = close.shift(-horizon) / close - 1.0
    y = (fwd - cost > 0.0).astype(int)
    y[fwd.isna()] = -1          # warmup tail: excluded below
    return y, fwd


def _brier(p: np.ndarray, y: np.ndarray) -> float:
    return float(np.mean((p - y) ** 2))


def _ece(p: np.ndarray, y: np.ndarray, bins: int = 10) -> float:
    edges = np.linspace(0.0, 1.0, bins + 1)
    ece = 0.0
    for a, b in zip(edges[:-1], edges[1:]):
        m = (p >= a) & (p < b if b < 1.0 else p <= b)
        if m.sum() > 0:
            ece += abs(float(p[m].mean()) - float(y[m].mean())) * float(m.sum())
    return ece / len(p)


def _auc(p: np.ndarray, y: np.ndarray) -> float:
    pos, neg = p[y == 1], p[y == 0]
    if len(pos) == 0 or len(neg) == 0:
        return float("nan")
    # Mann–Whitney via ranks (scikit would work too; kept dependency-light)
    order = np.argsort(p, kind="mergesort")
    ranks = np.empty_like(order, dtype=float)
    ranks[order] = np.arange(1, len(p) + 1)
    return float((ranks[y == 1].sum() - len(pos) * (len(pos) + 1) / 2)
                 / (len(pos) * len(neg)))


def train_pair(pair: str, df: pd.DataFrame, tau: float = TAU,
               regime: "pd.DataFrame | None" = None) -> dict:
    close, volume = df["close"], df["volume"]
    x = features(close, volume, regime)
    y, fwd = labels(close)
    valid = (y >= 0) & x.notna().all(axis=1)
    x, y, fwd = x[valid], y[valid], fwd[valid]
    n = len(x)
    if n < 1000:
        raise ValueError(f"{pair}: only {n} usable rows — need ≥1000")
    n_tr = int(n * SPLIT[0])
    n_cal = int(n * SPLIT[1])
    X_tr, y_tr = x.iloc[:n_tr], y.iloc[:n_tr]
    X_cal, y_cal = x.iloc[n_tr:n_tr + n_cal], y.iloc[n_tr:n_tr + n_cal]
    X_te, y_te = x.iloc[n_tr + n_cal:], y.iloc[n_tr + n_cal:]
    fwd_te = fwd.iloc[n_tr + n_cal:]

    import lightgbm as lgb
    from sklearn.isotonic import IsotonicRegression

    model = lgb.LGBMClassifier(**LGBM_PARAMS)
    model.fit(X_tr, y_tr)
    p_cal = model.predict_proba(X_cal)[:, 1]
    iso = IsotonicRegression(out_of_bounds="clip").fit(p_cal, y_cal.to_numpy())
    p_te_raw = model.predict_proba(X_te)[:, 1]
    p_te = np.clip(iso.predict(p_te_raw), 0.0, 1.0)

    y_te_a = y_te.to_numpy()
    brier_raw, brier_cal = _brier(p_te_raw, y_te_a), _brier(p_te, y_te_a)
    ece_raw, ece_cal = _ece(p_te_raw, y_te_a), _ece(p_te, y_te_a)
    auc = _auc(p_te, y_te_a)

    enters = p_te >= tau
    mean_all = float((fwd_te - COST).mean())
    mean_ent = float((fwd_te[enters] - COST).mean()) if enters.any() else float("nan")
    hit_ent = float((fwd_te[enters] > COST).mean()) if enters.any() else float("nan")

    rel = []
    edges = np.linspace(0.0, 1.0, 6)
    for a, b in zip(edges[:-1], edges[1:]):
        m = (p_te >= a) & (p_te < b if b < 1.0 else p_te <= b)
        if m.sum() >= 10:
            rel.append((round(a, 2), round(b, 2), int(m.sum()),
                        round(float(p_te[m].mean()), 3),
                        round(float(y_te_a[m].mean()), 3)))

    return {
        "pair": pair, "n": n, "n_test": int(len(y_te)),
        "brier_raw": round(brier_raw, 4), "brier_cal": round(brier_cal, 4),
        "ece_raw": round(ece_raw, 4), "ece_cal": round(ece_cal, 4),
        "auc": round(auc, 4),
        "tau": tau, "enter_rate": round(float(enters.mean()), 3),
        "mean_net_entered": None if math.isnan(mean_ent) else round(mean_ent * 100, 3),
        "mean_net_all": round(mean_all * 100, 3),
        "hit_entered": None if math.isnan(hit_ent) else round(hit_ent * 100, 1),
        "reliability": rel,
        "model": model, "iso": iso,
    }


def save_model(pair: str, model, iso, out_dir: pathlib.Path) -> tuple[str, str]:
    out_dir.mkdir(parents=True, exist_ok=True)
    stem = pair.replace("/", "-")
    mpath = out_dir / f"{stem}.lgb"
    cpath = out_dir / f"{stem}.iso"
    model.booster_.save_model(str(mpath))
    import joblib
    joblib.dump(iso, cpath)
    return str(mpath), str(cpath)


def predict(pair: str, state: dict, out_dir: pathlib.Path | None = None) -> float:
    """Phase-2 live interface: calibrated P(action-worthwhile) for one
    state dict (same feature names as training). Loads from disk."""
    out_dir = out_dir or pathlib.Path("/app/data/decision")
    stem = pair.replace("/", "-")
    import joblib
    import lightgbm as lgb
    booster = lgb.Booster(model_file=str(out_dir / f"{stem}.lgb"))
    iso = joblib.load(out_dir / f"{stem}.iso")
    row = pd.DataFrame([state])[booster.feature_name()]
    p = float(booster.predict(row)[0])
    return float(np.clip(iso.predict(np.array([p]))[0], 0.0, 1.0))


def run(pairs: list[str] | None = None) -> int:
    """Honest A/B: base features vs +regime, SAME rows (fair window =
    regime coverage after the publication lag), each variant its own
    registered ledger trial. A null result is a result."""
    from . import data, ledger

    pairs = pairs or ["BTC/USDT", "ETH/USDT"]
    out_dir = pathlib.Path("/app/data/decision")
    conn = ledger.connect(ledger.data_dir() / "ledger.db")
    regime = load_regime(ledger.data_dir())
    if regime is None:
        print("note: lse_regime.parquet absent — run `lse --regime`; "
              "training base only")
    for pair in pairs:
        try:
            df = data.load(ledger.data_dir(), pair, 60)
        except FileNotFoundError as e:
            print(f"skip {pair}: {e}")
            continue

        variants: list[tuple[str, object]] = [("base", None)]
        if regime is not None:
            # FAIR A/B: restrict both variants to the same rows (the
            # regime-coverage window after the max publication lag)
            lag = max(LAG_DAYS.values(), default=0)
            start = pd.Timestamp(str(regime["date"].min())) + pd.Timedelta(days=lag)
            start = start.tz_localize("UTC")
            df = df[df.index >= start]
            variants.append(("regime", regime))
        if len(df) < 1000:
            print(f"{pair}: only {len(df)} rows in the fair window — skip")
            continue

        print(f"\n=== decision model · {pair} · h={HORIZON} cost={COST:.4f}"
              f" · fair window {df.index[0].date()} → {df.index[-1].date()} ===")
        results = {}
        for name, reg in variants:
            rep = train_pair(pair, df, regime=reg)
            results[name] = rep
            if name == "base":
                mpath, cpath = save_model(pair, rep.pop("model"),
                                          rep.pop("iso"), out_dir)
                print(f"  saved base model → {mpath}")
            else:
                rep.pop("model", None)
                rep.pop("iso", None)
            print(f"  [{name:5s}] Brier {rep['brier_raw']} → cal {rep['brier_cal']}"
                  f" · ECE {rep['ece_raw']} → cal {rep['ece_cal']}"
                  f" · AUC {rep['auc']} · τ enters {rep['enter_rate']:.0%}"
                  f" · mean entered {rep['mean_net_entered']}%"
                  f" · always-enter {rep['mean_net_all']}%")
        if "regime" in results:
            b, g = results["base"], results["regime"]
            d_auc = g["auc"] - b["auc"]
            d_brier = g["brier_cal"] - b["brier_cal"]
            if d_auc > 0.01 and d_brier <= 0.001:
                verdict = "regime WINS (ranks better, calibrates as well)"
            elif d_auc > 0.01:
                verdict = ("regime ranks better (AUC) but calibrates WORSE "
                           "(Brier/ECE) — MIXED: calibration work needed "
                           "before its probabilities can be trusted")
            elif d_auc > 0:
                verdict = "marginal AUC gain with mixed calibration — inconclusive"
            else:
                verdict = "regime does NOT help (honest null)"
            print(f"  head-to-head: AUC Δ {d_auc:+.4f} · "
                  f"Brier Δ {d_brier:+.4f} → {verdict}")
        for name, rep in results.items():
            ledger.add(
                "decision_model",
                {"pair": pair, "variant": name, "horizon": HORIZON,
                 "cost": COST, "tau": TAU, "split": list(SPLIT),
                 "params": LGBM_PARAMS,
                 "regime_lags": LAG_DAYS if name == "regime" else None},
                (str(df.index[0]), str(df.index[-1])),
                n=rep["n"],
                metrics={k: rep[k] for k in
                         ("brier_raw", "brier_cal", "ece_raw", "ece_cal",
                          "auc", "enter_rate", "mean_net_entered",
                          "mean_net_all")},
                status="ok", conn=conn,
            )
    conn.close()
    return 0
