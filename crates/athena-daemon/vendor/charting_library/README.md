# TradingView Advanced Charts runtime — GOES IN THIS DIRECTORY

The full tools UI FOMO runs on their memecoin charts = this library with
OUR datafeed (exchange `ATHENA`, candles from bars.db — mints included).
Access is RESTRICTED: the repo is private and requires a signed
agreement. One manual step, the owner's:

1. **Request access** (free, reply≈ 1 week):
   https://www.tradingview.com/charting-library/
   — use a real email; sign the agreement they send back.
2. Approval gives GitHub SSH access to TradingView's private repo:
   `git@github.com:TradingView/charting_library.git`
3. Clone it and copy **its `charting_library/` folder contents** into
   THIS directory (you should end up with `charting_library.js`,
   `bundles/`, … next to this README).
   The `.gitignore` keeps the runtime out of GitHub (licensed code);
   this README stays.
4. Rebuild — everything else is already wired:
   `docker compose build athena && docker compose up -d athena`

Until the files exist, the dashboard's TradingView toggle falls back to
the public iframe widget (majors only) and says so on meme tabs. The
moment `charting_library.js` appears here, the full library takes over:
all coins (mints chartable — custom datafeed), drawing tools, and the
open position drawn as a real position line on the chart.
