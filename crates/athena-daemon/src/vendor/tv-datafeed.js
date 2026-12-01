// TradingView Advanced Charts DATAFEED (Datafeed API) — browser → our
// REST endpoints. Symbol format: ATHENA:<pair-or-mint> — a custom
// exchange, exactly the pattern FOMO uses (exchange "fomo"): the library
// draws, WE supply every candle (bars.db: Kraken majors + Gecko mints).
//
// Only hourly resolution is offered because that is what bars.db holds —
// no pretending a 1-minute feed we don't have.
(function () {
  'use strict';

  let meta = null;              // { pairs, labels, interval } — fetched once
  let metaPromise = null;
  const pollers = {};           // listenerGuid → interval id
  const SUPPORTED = ['60'];

  function ensureMeta() {
    if (meta) return Promise.resolve(meta);
    if (!metaPromise) {
      metaPromise = fetch('/api/status')
        .then(r => r.json())
        .then(s => {
          meta = {
            pairs: (s.chart && s.chart.pairs) || [],
            labels: (s.chart && s.chart.pair_labels) || {},
            interval: (s.chart && s.chart.interval_minutes) || 60,
          };
          return meta;
        })
        .catch(e => { metaPromise = null; throw e; });
    }
    return metaPromise;
  }

  function bare(sym) {
    return String(sym || '').replace(/^ATHENA:/, '');
  }

  // same adaptive precision rule as the self-hosted chart
  function precisionFor(px) {
    const p = px >= 1000 ? 2 : px >= 1 ? 4 : px >= 0.01 ? 6 : 8;
    return { pricescale: Math.pow(10, p), minmov: 1, precision: p };
  }

  function findPair(what) {
    const b = bare(what);
    return meta.pairs.find(p => p === b)
        || meta.pairs.find(p => p.toLowerCase() === b.toLowerCase())
        || meta.pairs.find(p => (meta.labels[p] || '').toLowerCase() === b.toLowerCase());
  }

  function barsUrl(pair, limit) {
    return `/api/bars?pair=${encodeURIComponent(pair)}&interval=60&limit=${limit}`;
  }

  const datafeed = {
    onReady(cb) {
      setTimeout(() => cb({
        supported_resolutions: SUPPORTED,
        exchanges: [{ value: 'ATHENA', name: 'Athena', desc: 'paper engine + Gecko' }],
        symbols_types: [{ name: 'crypto', value: 'crypto' }],
        supports_marks: false,
        supports_timescale_marks: false,
        supports_time: true,
      }), 0);
    },

    searchSymbol(userInput, exchange, symbolType, onResult) {
      ensureMeta().then(m => {
        const q = String(userInput || '').toUpperCase();
        const out = m.pairs.map(p => ({
          symbol: p,
          full_name: 'ATHENA:' + p,
          description: m.labels[p] || p,
          exchange: 'ATHENA',
          type: 'crypto',
        })).filter(r =>
          r.symbol.toUpperCase().includes(q) ||
          r.description.toUpperCase().includes(q));
        onResult(out);
      }).catch(() => onResult([]));
    },

    resolveSymbol(symbolName, onResolve, onError) {
      ensureMeta().then(m => {
        const p = findPair(symbolName);
        if (!p) { onError('unknown symbol: ' + symbolName); return; }
        // precision from the actual price (sub-penny mints!)
        fetch(barsUrl(p, 1))
          .then(r => (r.ok ? r.json() : []))
          .then(rows => {
            const last = rows.length ? rows[rows.length - 1].close : 1;
            const fm = precisionFor(last);
            onResolve({
              ticker: p,
              name: p,
              full_name: 'ATHENA:' + p,
              description: m.labels[p] || p,
              type: 'crypto',
              session: '24x7',
              timezone: 'Etc/UTC',
              exchange: 'ATHENA',
              minmov: fm.minmov,
              pricescale: fm.pricescale,
              has_intraday: true,
              has_daily: false,
              has_weekly_and_monthly: false,
              supported_resolutions: SUPPORTED,
              volume_precision: fm.precision,
              data_status: 'streaming',
            });
          })
          .catch(() => onError('bars unavailable for ' + symbolName));
      }).catch(() => onError('status unavailable'));
    },

    getBars(symbolInfo, resolution, periodParams, onResult, onError) {
      const pair = symbolInfo.ticker || symbolInfo.name;
      fetch(barsUrl(pair, 2000))
        .then(r => (r.ok ? r.json() : []))
        .then(rows => {
          const bars = rows
            .filter(r => r.time >= periodParams.from && r.time < periodParams.to)
            .map(r => ({
              time: r.time,          // unix SECONDS (bar open) — TV intraday format
              open: r.open, high: r.high, low: r.low, close: r.close,
              volume: r.volume,
            }));
          bars.sort((a, b) => a.time - b.time);
          // empty array = "no more data" → the library stops scrolling
          onResult(bars, { noData: bars.length === 0 });
        })
        .catch(() => onError('bars fetch failed'));
    },

    subscribeBars(symbolInfo, resolution, onTick, listenerGuid, onResetCacheNeededCallback) {
      const pair = symbolInfo.ticker || symbolInfo.name;
      let lastTime = 0;
      const poll = () => fetch(barsUrl(pair, 5))
        .then(r => (r.ok ? r.json() : []))
        .then(rows => {
          if (!rows.length) return;
          const r = rows[rows.length - 1];
          if (r.time <= lastTime) return;
          lastTime = r.time;
          onTick({
            time: r.time, open: r.open, high: r.high,
            low: r.low, close: r.close, volume: r.volume,
          });
        })
        .catch(() => {});   // transient blips: next poll recovers
      poll();
      pollers[listenerGuid] = setInterval(poll, 30000);
    },

    unsubscribeBars(listenerGuid) {
      if (pollers[listenerGuid]) {
        clearInterval(pollers[listenerGuid]);
        delete pollers[listenerGuid];
      }
    },
  };

  window.ATHENA_DATAFEED = datafeed;
})();
