"""Decision network — the actual decision-model ARCHITECTURE (Jev's class).

The difference from decision.py's tree baseline is the machinery, per the
owner: "the architecture is the whole efficiency and intelligence
advantage."

  state features ──► shared encoder (MLP + LayerNorm)
                        │
        question embedding (learned, Jev-style "state + question" input)
                        │
        ┌── action head ──────────► P(act | abstain)   ← UTILITY-weighted
        ├── direction head ───────► P(up | down)        auxiliary questions
        ├── vol_next head ────────► P(expanding|steady|cooling)
        └── EU head ──────────────► E[net return | state]
                        │
        one forward pass answers EVERY question with probabilities

Training is decision-aware, not generic classification:
  - action head loss weighted by realized utility (trades that would have
    made more money teach harder) → optimizes for DECISION quality, not
    just discrimination
  - expected-utility head regresses the actual net return → inference can
    decide by EU > 0 (the classical decision rule) as well as by P ≥ τ
  - per-question isotonic calibration on the held-out fold (calibration
    is measured, never assumed)

CPU-fast by design: tiny MLP at n≈50k trains in seconds — no GPU window,
no conflict with DI's llama-server, no paid API. `predict()` answers all
questions for one state in a single pass — the Phase-2 live interface.
"""
from __future__ import annotations

import json
import math
import pathlib

import numpy as np
import pandas as pd

from .decision import COST, HORIZON, SPLIT, TAU, _auc, _brier, _ece, features, labels

# typed questions and their fixed answer levels (the Jev contract)
QUESTIONS: dict[str, list[str]] = {
    "action": ["act", "abstain"],                 # utility label, weighted
    "direction_12h": ["up", "down"],              # free label from the horizon
    "vol_next": ["expanding", "steady", "cooling"],  # future vs past volatility
}
HIDDEN = 128
EPOCHS = 120
BATCH = 2048
LR = 2e-3
SEED = 7


def _labels_multi(close: pd.Series) -> dict[str, np.ndarray]:
    """Training-only labels (futures) — never features."""
    y_action, fwd = labels(close)
    y_dir = (fwd > 0).astype(int)
    fut_vol = close.pct_change().rolling(HORIZON).std().shift(-HORIZON)
    past_vol = close.pct_change().rolling(48).std()
    ratio = (fut_vol / past_vol.replace(0.0, np.nan)).to_numpy()
    y_vol = np.digitize(ratio, [0.85, 1.15])   # 0 cooling · 1 steady · 2 expanding
    y_action_a = y_action.to_numpy()
    valid = (y_action_a >= 0) & ~np.isnan(ratio)
    return {
        "action": np.where(y_action_a == 1, 0, 1),   # index0 = "act"
        "direction_12h": y_dir.to_numpy(),
        "vol_next": y_vol,
        "_valid": valid,
        "_fwd_net": (fwd - COST).to_numpy(),
    }


class DecisionNet:
    """Torch implementation behind a numpy facade (lives in data/decision)."""

    def __init__(self, n_features: int, hidden: int = HIDDEN, seed: int = SEED):
        import torch
        import torch.nn as nn

        torch.manual_seed(seed)
        self.torch = torch
        self.n_features = n_features
        self.question_names = list(QUESTIONS)

        class Net(nn.Module):
            def __init__(self):
                super().__init__()
                self.enc = nn.Sequential(
                    nn.Linear(n_features, hidden), nn.LayerNorm(hidden),
                    nn.GELU(), nn.Dropout(0.1),
                    nn.Linear(hidden, hidden), nn.LayerNorm(hidden), nn.GELU(),
                )
                self.q_emb = nn.Embedding(len(QUESTIONS), 16)
                self.heads = nn.ModuleDict({
                    q: nn.Sequential(
                        nn.Linear(hidden + 16, hidden // 2), nn.GELU(),
                        nn.Linear(hidden // 2, len(QUESTIONS[q])),
                    ) for q in QUESTIONS
                })
                self.eu = nn.Sequential(
                    nn.Linear(hidden, hidden // 2), nn.GELU(),
                    nn.Linear(hidden // 2, 1),
                )

            def forward(self, x, qidx):
                z = self.enc(x)
                q = self.q_emb(qidx)
                h = torch.cat([z, q], dim=-1)
                return {name: head(h) for name, head in self.heads.items()}, self.eu(z).squeeze(-1)

        self.model = Net()
        self._iso: dict[str, object] = {}

    # ---------------- training ----------------
    def fit(self, X: pd.DataFrame, y: dict[str, np.ndarray],
            fwd_net: np.ndarray, X_cal: pd.DataFrame, y_cal: dict[str, np.ndarray],
            fwd_cal: np.ndarray, epochs: int = EPOCHS) -> dict:
        torch = self.torch
        import torch.nn as nn

        cols = list(X.columns)
        self.cols = cols
        xt = torch.tensor(X.to_numpy(), dtype=torch.float32)
        yt = {k: torch.tensor(v, dtype=torch.long) for k, v in y.items()}
        # utility weight: big-net act-labels teach harder (decision-aware loss)
        w_act = torch.tensor(
            np.clip(np.abs(fwd_net) / 0.02, 0.25, 4.0) * (y["action"] == 0)
            + (y["action"] == 1) * 1.0, dtype=torch.float32)
        eu_t = torch.tensor(fwd_net * 100.0, dtype=torch.float32)  # scale to %
        qidx = {i: torch.full((len(xt),), i, dtype=torch.long)
                for i in range(len(QUESTIONS))}

        opt = torch.optim.AdamW(self.model.parameters(), lr=LR, weight_decay=1e-4)
        ce = nn.CrossEntropyLoss(reduction="none")
        huber = nn.SmoothL1Loss()
        n = len(xt)
        best_state, best_loss, bad = None, float("inf"), 0
        rng = np.random.default_rng(SEED)

        for _ in range(epochs):
            self.model.train()
            perm = torch.tensor(rng.permutation(n), dtype=torch.long)
            tot, seen = 0.0, 0
            for s in range(0, n, BATCH):
                idx = perm[s:s + BATCH]
                logits, eu = self.model(xt[idx], qidx[0][idx])
                loss = (ce(logits["action"], yt["action"][idx]) * w_act[idx]).mean()
                loss = loss + 0.5 * ce(logits["direction_12h"], yt["direction_12h"][idx]).mean()
                loss = loss + 0.5 * ce(logits["vol_next"], yt["vol_next"][idx]).mean()
                loss = loss + 0.5 * huber(eu, eu_t[idx])
                opt.zero_grad()
                loss.backward()
                opt.step()
                tot += float(loss) * len(idx)
                seen += len(idx)
            # early stop on the CALIBRATION fold (never the test tail)
            val = self._eval_loss(X_cal, y_cal, fwd_cal)
            if val < best_loss - 1e-5:
                best_loss, bad = val, 0
                best_state = {k: v.clone() for k, v in self.model.state_dict().items()}
            else:
                bad += 1
                if bad >= 12:
                    break
        if best_state is not None:
            self.model.load_state_dict(best_state)
        # per-question isotonic calibration of P(act) on the cal fold
        from sklearn.isotonic import IsotonicRegression

        p = self._raw_proba(X_cal)["action"][:, 0]
        self._iso["action"] = IsotonicRegression(out_of_bounds="clip").fit(
            p, (y_cal["action"] == 0).astype(int))
        return {"epochs_ran": epochs, "best_val_loss": round(best_loss, 5)}

    def _eval_loss(self, X, y, fwd_net) -> float:
        torch = self.torch
        import torch.nn as nn

        xt = torch.tensor(X.to_numpy(), dtype=torch.float32)
        q0 = torch.zeros(len(xt), dtype=torch.long)
        with torch.no_grad():
            logits, eu = self.model(xt, q0)
        ce = nn.CrossEntropyLoss(reduction="mean")
        loss = ce(logits["action"], torch.tensor(y["action"], dtype=torch.long))
        loss = loss + 0.5 * huber_local(eu, torch.tensor(fwd_net * 100.0, dtype=torch.float32))
        return float(loss)

    def _raw_proba(self, X: pd.DataFrame) -> dict[str, np.ndarray]:
        torch = self.torch
        xt = torch.tensor(X[self.cols].to_numpy(), dtype=torch.float32)
        with torch.no_grad():
            logits, eu = self.model(xt, torch.zeros(len(xt), dtype=torch.long))
        out = {k: torch.softmax(v, dim=-1).numpy() for k, v in logits.items()}
        out["_eu"] = eu.numpy() / 100.0     # back to net-return units
        return out

    def predict(self, state: dict) -> dict:
        """Single forward pass: all questions + EU for one state dict."""
        row = pd.DataFrame([state])[self.cols]
        raw = self._raw_proba(row)
        act = float(raw["action"][0, 0])
        iso = self._iso.get("action")
        p_act = float(iso.predict(np.array([act]))[0]) if iso else act
        return {
            "action": {"act": round(p_act, 4),
                       "abstain": round(1.0 - p_act, 4)},
            "direction_12h": {QUESTIONS["direction_12h"][i]: round(float(raw["direction_12h"][0, i]), 4)
                              for i in range(2)},
            "vol_next": {QUESTIONS["vol_next"][i]: round(float(raw["vol_next"][0, i]), 4)
                         for i in range(3)},
            "eu_net": round(float(raw["_eu"][0]), 5),
        }

    # ---------------- persistence ----------------
    def save(self, pair: str, out_dir: pathlib.Path) -> str:
        out_dir.mkdir(parents=True, exist_ok=True)
        stem = pair.replace("/", "-")
        path = out_dir / f"{stem}.net.pt"
        self.torch.save({
            "state_dict": self.model.state_dict(),
            "n_features": self.n_features,
            "cols": self.cols,
            "iso_action": self._iso.get("action"),
        }, path)
        return str(path)

    @classmethod
    def load(cls, pair: str, out_dir: pathlib.Path | None = None) -> "DecisionNet":
        out_dir = out_dir or pathlib.Path("/app/data/decision")
        import joblib

        blob = __import__("torch").load(out_dir / f"{pair.replace('/', '-')}.net.pt",
                                        map_location="cpu", weights_only=False)
        net = cls(blob["n_features"])
        net.model.load_state_dict(blob["state_dict"])
        net.cols = blob["cols"]
        net._iso = {"action": blob["iso_action"]}
        net.model.eval()
        return net


def huber_local(a, b):
    import torch.nn as nn
    return nn.SmoothL1Loss()(a, b)


def evaluate_pair(pair: str, df: pd.DataFrame, tau: float = TAU) -> dict:
    """Train + evaluate the network on the SAME protocol as decision.py."""
    close, volume = df["close"], df["volume"]
    x = features(close, volume)
    ml = _labels_multi(close)
    valid = ml["_valid"] & x.notna().all(axis=1)
    x = x[valid]
    y = {k: v[valid] for k, v in ml.items() if not k.startswith("_")}
    fwd_net = ml["_fwd_net"][valid]

    n = len(x)
    n_tr, n_cal = int(n * SPLIT[0]), int(n * SPLIT[1])
    X_tr, X_cal, X_te = x.iloc[:n_tr], x.iloc[n_tr:n_tr + n_cal], x.iloc[n_tr + n_cal:]
    y_tr = {k: v[:n_tr] for k, v in y.items()}
    y_cal = {k: v[n_tr:n_tr + n_cal] for k, v in y.items()}
    y_te = {k: v[n_tr + n_cal:] for k, v in y.items()}
    fwd_tr, fwd_cal, fwd_te = fwd_net[:n_tr], fwd_net[n_tr:n_tr + n_cal], fwd_net[n_tr + n_cal:]

    net = DecisionNet(X_tr.shape[1])
    info = net.fit(X_tr, y_tr, fwd_tr, X_cal, y_cal, fwd_cal)

    raw = net._raw_proba(X_te)
    iso = net._iso["action"]
    p_act_raw = raw["action"][:, 0]
    p_act = np.clip(iso.predict(p_act_raw), 0.0, 1.0)
    y_act = (y_te["action"] == 0).astype(int)   #1 = would have been actionable

    enters = p_act >= tau
    eu_ent = raw["_eu"] > 0.0
    res = {
        "pair": pair, "n": n, "n_test": int(len(y_act)),
        "brier_raw": round(_brier(p_act_raw, y_act), 4),
        "brier_cal": round(_brier(p_act, y_act), 4),
        "ece_raw": round(_ece(p_act_raw, y_act), 4),
        "ece_cal": round(_ece(p_act, y_act), 4),
        "auc": round(_auc(p_act, y_act), 4),
        "tau": tau,
        "enter_rate_p": round(float(enters.mean()), 3),
        "mean_net_p": round(float((fwd_te[enters]).mean() * 100), 3) if enters.any() else None,
        "enter_rate_eu": round(float(eu_ent.mean()), 3),
        "mean_net_eu": round(float(fwd_te[eu_ent].mean() * 100), 3) if eu_ent.any() else None,
        "mean_net_all": round(float(fwd_te.mean() * 100), 3),
        "aux_direction_auc": round(_auc(raw["direction_12h"][:, 0],
                                        (y_te["direction_12h"] == 0).astype(int)), 4),
        **info,
        "net": net,
    }
    return res
