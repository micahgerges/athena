# TradingView Advanced Charts runtime — GOES IN THIS DIRECTORY

The full tools UI FOMO runs on their memecoin charts = this library with
OUR datafeed (exchange `ATHENA`, candles from bars.db — mints included).
Access is RESTRICTED: the repo is private and requires a signed
agreement. One manual step, the owner's:

1. **Request access** (free, reply ≈ 1 week) — official landing page
   with the access-request form:
   https://www.tradingview.com/advanced-charts/
   (the /charting-library/ path I first gave was dead; this is the one
   linked from the official "Get started" docs)
   — use a real email; sign the agreement they send back.
2. Approval → GitHub invitation to the private repo
   `github.com/tradingview/charting_library`.
3. Copy the repo's **`charting_library/`** folder contents into THIS
   directory (you should end up with `charting_library.js`, `bundles/`,
   … next to this README; the repo's `datafeeds/` sample is NOT needed —
   we ship our own datafeed at `src/vendor/tv-datafeed.js`).
4. Rebuild — everything else is already wired:
   `docker compose build athena && docker compose up -d athena`

**License note (from the official docs):** the library is NOT
redistributable — no part may appear in any public repository. The
`.gitignore` here keeps every runtime file out of GitHub (only this
README is committed); keep it that way.

Until the files exist, the dashboard's TradingView toggle falls back to
the public iframe widget (majors only) and says so on meme tabs. The
moment `charting_library.js` appears here, the full library takes over:
all coins (mints chartable — custom datafeed), drawing tools, and the
open position drawn as a real position line on the chart.
