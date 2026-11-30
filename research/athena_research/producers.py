"""Model producers — Kronos, Chronos, LightGBM.

Every heavy import is guarded: a missing dependency or a model that fails to
load becomes a ProducerError, which the bench records in the trial ledger.
The harness never crashes because one model is unhappy.

Kronos note (upstream issue #415): their predictor never calls .eval(), so
dropout stays active at inference and forecasts are noisy. We call
`model.eval()` + `torch.inference_mode()` ourselves — the 2-line fix.
"""
from __future__ import annotations

import os
import random

import numpy as np
import pandas as pd

# "cpu" (default — DI's llama-server owns the 3060 Ti, ~7/8GB) or "cuda"
# for a time-sliced GPU window. See research/README.md § GPU.
DEVICE = os.environ.get("ATHENA_DEVICE", "cpu")


class ProducerError(RuntimeError):
    pass


# ---------------------------------------------------------------- features
def _features(bars: pd.DataFrame) -> pd.DataFrame:
    c = bars["close"]
    r = c.pct_change()
    f = pd.DataFrame(index=bars.index)
    f["r"] = r
    for lag in (2, 3, 6, 12, 24, 48, 72):
        f[f"r{lag}"] = r.shift(lag)
    f["mom20"] = c / c.shift(20) - 1.0
    f["ewma06"] = r.ewm(alpha=0.06, min_periods=10).mean()
    f["vol24"] = r.rolling(24).std()
    f["vol72"] = r.rolling(72).std()
    f["vol_ratio"] = f["vol24"] / f["vol72"]
    f["volchg"] = bars["volume"].pct_change()
    f["hour"] = bars.index.hour
    f["dow"] = bars.index.dayofweek
    return f


# ---------------------------------------------------------------- lightgbm
def lgbm_forecast(
    bars: pd.DataFrame,
    h: int,
    origins: list[int],
    train_end: int,
    seed: int = 42,
) -> pd.Series:
    """Train once on pre-OOS bars (labels strictly before train_end), predict
    the bench origins. v1 honesty note: single fit, no walk-forward retrain
    yet — that arrives with M2's harness."""
    try:
        import lightgbm as lgb
    except ImportError as e:  # pragma: no cover
        raise ProducerError(f"lightgbm not installed: {e}") from e

    feats = _features(bars)
    target = bars["close"].shift(-h) / bars["close"] - 1.0

    X = feats.to_numpy(dtype=np.float64)
    y = target.to_numpy(dtype=np.float64)
    rows = np.flatnonzero(~np.isnan(y))
    # no label leakage: train rows must END before the OOS window
    tr = rows[(rows >= 72) & (rows + h < train_end)]
    if len(tr) < 1000:
        raise ProducerError(f"too few training rows ({len(tr)})")

    model = lgb.LGBMRegressor(
        n_estimators=300,
        learning_rate=0.05,
        num_leaves=31,
        min_child_samples=200,
        subsample=0.9,
        colsample_bytree=0.9,
        seed=seed,
        n_jobs=2,
        verbosity=-1,
    )
    model.fit(X[tr], y[tr])

    o = np.asarray(origins, dtype=int)
    pred = model.predict(X[o])
    return pd.Series(pred, index=pd.Index([bars.index[i] for i in o], name="ts"))


# ---------------------------------------------------------------- kronos
KRONOS_MODEL = "NeoQuasar/Kronos-small"
KRONOS_TOKENIZER = "NeoQuasar/Kronos-Tokenizer-base"


def kronos_forecast(
    bars: pd.DataFrame,
    h: int,
    origins: list[int],
    context: int = 512,
    batch: int = 16,
    seed: int = 42,
) -> pd.Series:
    try:
        from model import Kronos, KronosPredictor, KronosTokenizer
    except ImportError as e:
        raise ProducerError(f"Kronos repo not on PYTHONPATH: {e}") from e
    try:
        import torch
    except ImportError as e:  # pragma: no cover
        raise ProducerError(f"torch not installed: {e}") from e

    random.seed(seed)
    np.random.seed(seed)
    torch.manual_seed(seed)
    torch.set_num_threads(4)
    if DEVICE.startswith("cuda") and not torch.cuda.is_available():
        raise ProducerError(
            "ATHENA_DEVICE=cuda but torch has no CUDA build — rebuild with "
            "ATHENA_TORCH_INDEX=cu124 docker compose build research"
        )

    tokenizer = KronosTokenizer.from_pretrained(KRONOS_TOKENIZER)
    model = Kronos.from_pretrained(KRONOS_MODEL)
    model.eval()  # ← the #415 fix; upstream never calls this
    model = model.to(DEVICE)
    predictor = KronosPredictor(model, tokenizer, device=DEVICE, max_context=context)

    ohlcv = ["open", "high", "low", "close", "volume"]
    results: dict[pd.Timestamp, float] = {}

    def _one(t: int) -> float:
        sl = bars.iloc[t - context + 1 : t + 1]
        x_df = sl[ohlcv].reset_index(drop=True)
        x_ts = pd.Series(sl.index)  # pandas 3: index.to_numpy() → int64 (breaks .dt)
        y_ts = pd.Series(pd.date_range(sl.index[-1] + pd.Timedelta(hours=1), periods=h, freq="h"))
        with torch.inference_mode():
            pred = predictor.predict(
                df=x_df, x_timestamp=x_ts, y_timestamp=y_ts,
                pred_len=h, T=1.0, top_p=0.9, sample_count=1, verbose=False,
            )
        pred_close = float(pred["close"].iloc[-1])
        return pred_close / float(bars["close"].iloc[t]) - 1.0

    try:  # fast path: their batch API (signature differs across versions)
        xs, xts, yts = [], [], []
        for t in origins:
            sl = bars.iloc[t - context + 1 : t + 1]
            xs.append(sl[ohlcv].reset_index(drop=True))
            xts.append(pd.Series(sl.index))
            yts.append(pd.Series(pd.date_range(sl.index[-1] + pd.Timedelta(hours=1), periods=h, freq="h")))
        preds = None
        with torch.inference_mode():
            for s in range(0, len(origins), batch):
                chunk_t = origins[s : s + batch]
                out = predictor.predict_batch(
                    df_list=xs[s : s + batch],
                    x_timestamp_list=xts[s : s + batch],
                    y_timestamp_list=yts[s : s + batch],
                    pred_len=h, T=1.0, top_p=0.9, sample_count=1, verbose=False,
                )
                for t, row in zip(chunk_t, out):
                    if preds is None:
                        preds = {}
                    preds[t] = float(row["close"].iloc[-1]) / float(bars["close"].iloc[t]) - 1.0
        results = preds or {}
    except Exception as e:  # TypeError/AttributeError on signature drift → loop
        print(f"  kronos: batch path failed ({type(e).__name__}: {e}) — falling back to per-origin")
        results = {t: _one(t) for t in origins}

    idx = pd.Index([bars.index[i] for i in origins], name="ts")
    return pd.Series([results[t] for t in origins], index=idx)


# ---------------------------------------------------------------- chronos
CHRONOS_MODEL_IDS = (
    "amazon/chronos-2-base",
    "amazon/chronos-2",
    "amazon/chronos-t5-small",
)


def _chronos_last(t: "object", h: int) -> "object":
    """[batch, samples, plen] (or [batch, plen]) tensor → price at step h-1,
    averaged over samples."""
    import torch

    if not isinstance(t, torch.Tensor):
        t = torch.as_tensor(t)
    if t.ndim == 2:  # (batch, plen)
        return t[:, h - 1]
    if t.ndim == 3:  # (batch, samples, plen) — plen axis identified by size
        if t.shape[-1] == h:
            return t[:, :, h - 1].mean(dim=1)
        if t.shape[1] == h:
            return t[:, h - 1, :].mean(dim=2)
    raise ProducerError(f"unexpected chronos output shape {tuple(t.shape)} for h={h}")


def chronos_forecast(
    bars: pd.DataFrame,
    h: int,
    origins: list[int],
    context: int = 512,
    num_samples: int = 20,
    seed: int = 42,
) -> pd.Series:
    try:
        from chronos import ChronosPipeline
    except ImportError as e:
        raise ProducerError(f"chronos not installed: {e}") from e
    try:
        import torch
    except ImportError as e:  # pragma: no cover
        raise ProducerError(f"torch not installed: {e}") from e

    torch.manual_seed(seed)
    torch.set_num_threads(4)

    pipeline = None
    loaded = None
    errors = []
    if DEVICE.startswith("cuda") and not torch.cuda.is_available():
        raise ProducerError("ATHENA_DEVICE=cuda but torch has no CUDA build")
    for mid in CHRONOS_MODEL_IDS:
        try:
            pipeline = ChronosPipeline.from_pretrained(mid, device_map=DEVICE)
            loaded = mid
            break
        except Exception as e:
            errors.append(f"{mid}: {e}")
    if pipeline is None:
        raise ProducerError("no chronos model loaded: " + " | ".join(errors))

    close = bars["close"].to_numpy(dtype=np.float32)
    ctx = np.stack(
        [close[max(0, t - context + 1) : t + 1] for t in origins]
    )  # ragged → shorter contexts for early origins (all ≥72 warmup rows)
    # Chunked inference: 639-wide OOM'd python at 18GB on CPU (2026-11-30),
    # chunk 48 OOM'd CUDA at 6.78GB (chronos-2 GPU activations) — tune per
    # device: ATHENA_CHRONOS_CHUNK (cpu default 48, gpu runs use 12).
    chunk = max(1, int(os.environ.get("ATHENA_CHRONOS_CHUNK", "48")))
    lasts = []
    with torch.inference_mode():
        for s in range(0, len(origins), chunk):
            ctx_t = torch.from_numpy(ctx[s : s + chunk])
            out = pipeline.predict(ctx_t, prediction_length=h, num_samples=num_samples)
            lasts.append(_chronos_last(out, h))
    last = torch.cat(lasts, dim=0)  # predicted price at t+h, per origin
    now = np.array([close[t] for t in origins], dtype=np.float32)
    pred = (last.numpy() - now) / now
    idx = pd.Index([bars.index[i] for i in origins], name="ts")
    out_s = pd.Series(pred, index=idx)
    out_s.attrs["model"] = loaded  # recorded by the bench into the ledger
    return out_s
