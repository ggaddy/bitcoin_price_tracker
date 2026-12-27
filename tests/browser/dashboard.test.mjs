import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { chromium } from 'playwright';

let browser, staticFiles, cspPolicy;
const now = 1700000000;
const providers = ['CoinGecko', 'Coinbase', 'Kraken', 'Gemini'];

function report(overrides = {}) {
  return {
    status: 'LIVE', stale: false, source_max_age_seconds: 90, evaluated_at_unix: now,
    fetched_at_unix: now, fetched_age_seconds: 0, active_viewers: 1, warnings: [],
    average_price: 100150, spread: 300, refresh_succeeded: true, refreshing: false,
    coverage: { configured_source_count: 4, fresh_source_count: 4, contributing_sources: [...providers] },
    sources: providers.map((source, index) => ({ source, price_usd: 100000 + index * 100,
      last_success_at_unix: now, quote_kind: ['aggregate', 'spot', 'last_trade', 'bid'][index], age_seconds: 0, freshness: 'fresh' })),
    provider_health: providers.map(source => ({ source, last_attempt: { outcome: 'success', attempted_at_unix: now } })),
    ...overrides,
  };
}

const unavailable = () => report({ status: 'UNAVAILABLE', stale: true, sources: [], average_price: null, spread: null,
  coverage: { configured_source_count: 4, fresh_source_count: 0, contributing_sources: [] } });
const unavailableWithRefresh = () => ({ ...unavailable(), refreshing: true });
const newsFeed = title => [{ title, link: 'https://news.bitcoin.com/story/' }];

function sseFrame(event, data) {
  const payload = typeof data === 'string' ? data : JSON.stringify(data);
  return `event: ${event}\ndata: ${payload}\n\n`;
}

before(async () => {
  browser = await chromium.launch({ headless: true });
  staticFiles = new Map(await Promise.all([
    ['/', '../../src/ui.html', 'text/html; charset=utf-8'],
    ['/assets/dashboard.js', '../../src/dashboard.js', 'text/javascript; charset=utf-8'],
    ['/assets/dashboard.css', '../../src/dashboard.css', 'text/css; charset=utf-8'],
  ].map(async ([path, file, type]) => [path, { body: await readFile(new URL(file, import.meta.url)), type }])));
  const ui = await readFile(new URL('../../src/ui.rs', import.meta.url), 'utf8');
  cspPolicy = ui.match(/"(default-src [^"]+)"/)[1];
});

after(async () => {
  await browser?.close();
});

// Each test runs against a dedicated hermetic local HTTP server so EventSource
// streams remain genuinely open over TCP and res.on('close') measures exact
// browser socket cancellation without route.fulfill() premature EOFs.
async function setup(t, options = {}) {
  const openStreams = new Set();
  let totalStreams = 0, activeStreams = 0, maxStreams = 0;
  let prices = 0, newsRequests = 0, presenceRequests = 0;

  const writeSseHeaders = (res, status = 200, extraHeaders = {}) => {
    res.writeHead(status, {
      'Content-Type': 'text/event-stream',
      'Cache-Control': 'no-store',
      'X-Accel-Buffering': 'no',
      'Content-Security-Policy': cspPolicy,
      ...extraHeaders,
    });
  };

  const server = createServer((req, res) => {
    const pathname = new URL(req.url, 'http://localhost').pathname;
    if (pathname === '/api/events') {
      const attempt = ++totalStreams;
      activeStreams++;
      maxStreams = Math.max(maxStreams, activeStreams);
      openStreams.add(res);
      res.on('close', () => {
        if (openStreams.delete(res)) activeStreams--;
      });
      if (options.events) {
        return options.events(req, res, attempt, { writeSseHeaders, sseFrame });
      }
      writeSseHeaders(res);
      const initialPrice = typeof options.initialPrice === 'function' ? options.initialPrice(attempt) : (options.initialPrice ?? report());
      const initialNews = typeof options.initialNews === 'function' ? options.initialNews(attempt)
        : (options.initialNews ?? { items: null, stale: true, refreshing: false });
      if (initialPrice !== null) res.write(sseFrame('price', initialPrice));
      if (initialNews !== null) res.write(sseFrame('news', initialNews));
      return;
    }
    if (pathname === '/api/price') {
      const attempt = ++prices;
      if (options.price) return options.price(req, res, attempt);
      res.writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store', 'Content-Security-Policy': cspPolicy });
      res.end(JSON.stringify(report()));
      return;
    }
    if (pathname === '/api/news') {
      const attempt = ++newsRequests;
      if (options.news) return options.news(req, res, attempt);
      res.writeHead(503, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store', 'Content-Security-Policy': cspPolicy });
      res.end(JSON.stringify({ items: null, stale: true, refreshing: false }));
      return;
    }
    if (pathname === '/api/presence') {
      presenceRequests++;
      res.writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store', 'Content-Security-Policy': cspPolicy });
      res.end(JSON.stringify({ active_viewers: 1 }));
      return;
    }
    const file = staticFiles.get(pathname);
    res.writeHead(file ? 200 : 404, {
      'Content-Type': file?.type ?? 'text/plain',
      'Content-Security-Policy': cspPolicy,
      'Cache-Control': 'no-store',
    });
    res.end(file?.body ?? 'Not found');
  });

  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const origin = process.env.BTC_APP_URL ? process.env.BTC_APP_URL.replace(/\/$/, '') : `http://127.0.0.1:${server.address().port}`;

  const context = await browser.newContext({
    viewport: options.viewport ?? { width: 1200, height: 900 },
    reducedMotion: options.reducedMotion ?? 'no-preference',
  });
  context.setDefaultTimeout(4000);
  const errors = [];
  context.on('page', page => {
    page.on('pageerror', error => errors.push(error.message));
  });
  await context.addInitScript(() => {
    window.testHidden = false;
    Object.defineProperty(document, 'hidden', { get: () => window.testHidden });
    Object.defineProperty(document, 'visibilityState', { get: () => window.testHidden ? 'hidden' : 'visible' });
    window.changeVisibility = hidden => { window.testHidden = hidden; document.dispatchEvent(new Event('visibilitychange')); };
    window.unhandled = [];
    window.cspViolations = [];
    window.addEventListener('securitypolicyviolation', event => window.cspViolations.push(event.violatedDirective));
    window.addEventListener('unhandledrejection', event => window.unhandled.push(String(event.reason)));
  });
  if (options.init) await context.addInitScript(options.init, options.initArg);
  await context.route('**/*', route => {
    const url = route.request().url();
    if (!url.startsWith(origin + '/')) {
      errors.push(`Unexpected external request: ${url}`);
      return route.abort();
    }
    return route.continue();
  });

  const page = await context.newPage();
  await page.clock.install();
  t.after(async () => {
    try {
      assert.deepEqual(errors, []);
      for (const tab of context.pages()) assert.deepEqual(await tab.evaluate(() => window.unhandled ?? []), []);
      for (const tab of context.pages()) assert.deepEqual(await tab.evaluate(() => window.cspViolations ?? []), []);
    } finally {
      await context.close();
      for (const res of openStreams) res.destroy();
      server.closeAllConnections();
      await new Promise(resolve => server.close(resolve));
    }
  });

  await page.goto(origin);
  return {
    page,
    context,
    origin,
    streams: () => totalStreams,
    activeStreams: () => activeStreams,
    maxStreams: () => maxStreams,
    prices: () => prices,
    newsRequests: () => newsRequests,
    presenceRequests: () => presenceRequests,
    pushPrice: data => { for (const res of openStreams) res.write(sseFrame('price', data)); },
    pushNews: data => { for (const res of openStreams) res.write(sseFrame('news', data)); },
    pushViewers: count => { for (const res of openStreams) res.write(sseFrame('viewers', count)); },
    pushPing: () => { for (const res of openStreams) res.write(sseFrame('ping', '1')); },
    dropStreams: () => { for (const res of [...openStreams]) res.end(); },
    waitForNoActiveStreams: async () => {
      for (let i = 0; activeStreams > 0 && i < 200; i++) await new Promise(r => setTimeout(r, 10));
      assert.equal(activeStreams, 0);
    },
  };
}

async function text(page, id, expected) {
  try {
    await page.waitForFunction(({ id, expected }) => document.getElementById(id).textContent.includes(expected), { id, expected });
  } catch (error) {
    throw new Error(`${id}: expected ${expected}, got ${await page.locator('#' + id).textContent()}`, { cause: error });
  }
}

async function tick(page, ms) {
  await page.clock.runFor(ms);
}

test('viewer events only update the count and preserve quote ages', async t => {
  const app = await setup(t);
  await text(app.page, 'status', 'LIVE');
  await tick(app.page, 5000);
  const card = await app.page.locator('#sources article').first().elementHandle();
  app.pushViewers(123);
  await app.page.waitForFunction(() => document.querySelector('#viewers').textContent === '123', null, { polling: 20 });
  assert.ok(await card.evaluate(el => el.isConnected));
  app.pushViewers(-1);
  await tick(app.page, 2000);
  assert.equal(await app.page.locator('#viewers').textContent(), '123');
  assert.ok(parseInt(await app.page.locator('.source-detail').first().textContent(), 10) >= 6);
  assert.equal(app.streams(), 1);
});

test('SSE stream delivers live prices and headlines over one persistent connection without polling', async t => {
  const app = await setup(t, {
    initialNews: { items: newsFeed('Streamed headline'), stale: false, refreshing: false },
  });
  await text(app.page, 'status', 'LIVE');
  await text(app.page, 'sources', 'Coinbase');
  await text(app.page, 'feed-list', 'Streamed headline');
  assert.equal(app.streams(), 1);
  assert.equal(app.activeStreams(), 1);
  assert.equal(app.prices(), 0, 'SSE mode must not poll /api/price');
  assert.equal(app.newsRequests(), 0, 'SSE mode must not poll /api/news');
  assert.equal(app.presenceRequests(), 0, 'SSE mode retires POST /api/presence heartbeats');

  // Keep stream alive across 30s with server ping frames; zero extra HTTP requests fire.
  await tick(app.page, 15000);
  app.pushPing();
  await tick(app.page, 15000);
  app.pushPing();
  assert.equal(app.streams(), 1);
  assert.equal(app.maxStreams(), 1);
  assert.equal(app.prices(), 0);
  assert.equal(app.presenceRequests(), 0);
});

test('cold startup stream renders Loading... and upgrades immediately on pushed quote without polling retries', async t => {
  const app = await setup(t, { initialPrice: unavailableWithRefresh() });
  await text(app.page, 'status', 'UNAVAILABLE');
  assert.equal(await app.page.locator('#avg').textContent(), 'Loading...');
  assert.equal(await app.page.locator('#avg').evaluate(el => el.classList.contains('hero-price--stale')), false);
  assert.equal(app.streams(), 1);

  app.pushPrice(report());
  await text(app.page, 'status', 'LIVE');
  assert.match(await app.page.locator('#avg').textContent(), /100\u2009150\.00/);
  assert.equal(app.streams(), 1, 'live push reused the single open SSE stream');
  assert.equal(await app.page.locator('#warnings').textContent(), 'None');
});

test('waking from idle shows dimmed last stored average while refreshing and swaps smoothly to live on push', async t => {
  const stale = report({
    status: 'STALE', stale: true, refreshing: true, average_price: null, spread: null,
    coverage: { configured_source_count: 4, fresh_source_count: 0, contributing_sources: [] },
  });
  stale.sources.forEach(source => { source.age_seconds = 300; source.freshness = 'stale'; source.last_success_at_unix = now - 300; });
  stale.sources.push({ source: 'LegacyExchange', price_usd: 999999, last_success_at_unix: now - 300, quote_kind: 'unknown', age_seconds: 300, freshness: 'stale' });

  const app = await setup(t, { initialPrice: stale });
  await text(app.page, 'status', 'STALE');
  assert.match(await app.page.locator('#avg').textContent(), /100\u2009150\.00/);
  assert.equal(await app.page.locator('#avg').evaluate(el => el.classList.contains('hero-price--stale')), true);
  assert.equal(await app.page.locator('#spread').textContent(), '-');
  await text(app.page, 'coverage', '0 of 4 sources fresh');
  await text(app.page, 'coverage', 'while updating');

  app.pushPrice(report());
  await text(app.page, 'status', 'LIVE');
  assert.match(await app.page.locator('#avg').textContent(), /100\u2009150\.00/);
  assert.equal(await app.page.locator('#avg').evaluate(el => el.classList.contains('hero-price--stale')), false);
  assert.match(await app.page.locator('#spread').textContent(), /300\.00/);
  assert.equal(app.streams(), 1);
});

test('empty database without active refresh still reports Unavailable', async t => {
  const { page } = await setup(t, { initialPrice: unavailable() });
  await text(page, 'status', 'UNAVAILABLE');
  assert.equal(await page.locator('#avg').textContent(), 'Unavailable');
  assert.equal(await page.locator('#avg').evaluate(el => el.classList.contains('hero-price--stale')), false);
});

test('first load renders source semantics, coverage, and safe variable text', async t => {
  const data = report();
  data.sources[0].source = '<img src=x onerror=alert(1)>';
  data.coverage.contributing_sources[0] = data.sources[0].source;
  data.provider_health[0].source = data.sources[0].source;
  data.provider_health[0].last_attempt = { outcome: 'failure', error: { message: '<script>bad()</script>' } };
  data.status = 'DEGRADED';
  const { page } = await setup(t, { initialPrice: data });
  await text(page, 'status', 'DEGRADED');
  await text(page, 'coverage', '4 of 4');
  await text(page, 'sources', 'last trade');
  await text(page, 'sources', '<script>bad()</script>');
  assert.equal(await page.locator('#sources img, #sources script').count(), 0);
  assert.match(await page.locator('#avg').textContent(), /100\u2009150\.00/);
  assert.equal(await page.locator('[role=status]').count(), 2);
  assert.equal(await page.locator('#warnings').getAttribute('aria-live'), null);
  if (process.env.BTC_SCREENSHOT_DIR) await page.screenshot({ path: `${process.env.BTC_SCREENSHOT_DIR}/desktop.png`, fullPage: true });
});

test('freshness expires between pushed events without upgrading unknown or future quotes', async t => {
  const data = report({
    status: 'DEGRADED', stale: true,
    coverage: { configured_source_count: 4, fresh_source_count: 1, contributing_sources: ['CoinGecko'] },
  });
  data.sources[0].age_seconds = 88;
  data.sources[1] = { ...data.sources[1], age_seconds: null, freshness: 'unknown', last_success_at_unix: null };
  data.sources[2] = { ...data.sources[2], age_seconds: null, freshness: 'future', last_success_at_unix: now + 60 };
  data.sources[3] = { ...data.sources[3], age_seconds: 95, freshness: 'stale', last_success_at_unix: now - 95 };
  const { page } = await setup(t, { initialPrice: data });
  await text(page, 'status', 'DEGRADED');
  await text(page, 'coverage', '1 of 4');
  await tick(page, 3000);
  await text(page, 'status', 'STALE');
  await text(page, 'coverage', '0 of 4 sources fresh');
  await text(page, 'sources', 'Age unknown');
});

test('LIVE expires locally as coverage drops', async t => {
  const data = report();
  data.sources[0].age_seconds = 88;
  data.sources.slice(1).forEach(s => { s.age_seconds = 89; });
  const { page } = await setup(t, { initialPrice: data });
  await text(page, 'status', 'LIVE');
  await tick(page, 1100);
  await text(page, 'status', 'DEGRADED');
  await tick(page, 1100);
  await text(page, 'status', 'STALE');
});

for (const failure of ['disconnect', 'non-json', 'invalid-contract', '429', '500', '503']) {
  test(`SSE ${failure} retains quotes, closes broken stream, and recovers`, async t => {
    const app = await setup(t, {
      events: (req, res, attempt, { writeSseHeaders, sseFrame }) => {
        if (attempt === 1) {
          writeSseHeaders(res);
          res.write(sseFrame('price', report()));
          return;
        }
        if (attempt === 2) {
          if (failure === 'disconnect') return req.socket.destroy();
          if (failure === 'non-json') {
            writeSseHeaders(res);
            res.write('event: price\ndata: <html>proxy error</html>\n\n');
            return;
          }
          if (failure === 'invalid-contract') {
            writeSseHeaders(res);
            res.write(sseFrame('price', { sources: [] }));
            return;
          }
          res.writeHead(Number(failure), { 'Content-Type': 'application/json', 'Retry-After': '1' });
          res.end(JSON.stringify({ error: 'temporary overload' }));
          return;
        }
        writeSseHeaders(res);
        res.write(sseFrame('price', report({ active_viewers: 2 })));
      },
    });
    await text(app.page, 'status', 'LIVE');
    const average = await app.page.locator('#avg').textContent();

    // Force stream 1 to drop so attempt 2 hits the injected fault.
    app.dropStreams();
    await text(app.page, 'status', 'OFFLINE');
    assert.equal(await app.page.locator('#avg').textContent(), average);
    await text(app.page, 'sources', 'CoinGecko');
    await text(app.page, 'note', 'Retaining');
    await tick(app.page, 5100);
    await app.waitForNoActiveStreams().catch(() => {});
    await tick(app.page, 5100);
    await text(app.page, 'status', 'LIVE');
    await text(app.page, 'viewers', '2');
    assert.equal(app.maxStreams(), 1, 'reconnects must never overlap an open EventSource');
  });
}

for (const kind of ['503', 'non-json', 'invalid-contract']) {
  test(`initial SSE ${kind} fault leaves Connecting, shows Unavailable, and recovers`, async t => {
    const app = await setup(t, {
      events: (req, res, attempt, { writeSseHeaders, sseFrame }) => {
        if (attempt === 1) {
          if (kind === '503') {
            res.writeHead(503, { 'Content-Type': 'application/json' });
            res.end('{}');
            return;
          }
          writeSseHeaders(res);
          res.write(kind === 'non-json' ? 'event: price\ndata: not-json\n\n' : sseFrame('price', { sources: [] }));
          return;
        }
        writeSseHeaders(res);
        res.write(sseFrame('price', report()));
      },
    });
    await text(app.page, 'status', 'OFFLINE');
    await text(app.page, 'avg', 'Unavailable');
    await app.waitForNoActiveStreams();
    await tick(app.page, 5100);
    await text(app.page, 'status', 'LIVE');
  });
}

test('stalled SSE connect headers abort at 8s deadline and reconnect cleanly', async t => {
  const app = await setup(t, {
    events: (req, res, attempt, { writeSseHeaders, sseFrame }) => {
      if (attempt === 1) return; // Never send response headers on attempt 1.
      writeSseHeaders(res);
      res.write(sseFrame('price', report()));
    },
  });
  await text(app.page, 'status', 'Connecting');
  for (let i = 0; i < 200 && app.streams() < 1; i++) await new Promise(r => setTimeout(r, 10));
  await tick(app.page, 8200);
  await text(app.page, 'status', 'OFFLINE');
  await app.waitForNoActiveStreams();
  await tick(app.page, 5100);
  await text(app.page, 'status', 'LIVE');
  assert.equal(app.maxStreams(), 1);
});

test('silent half-open SSE stream trips 35s watchdog, closes socket, and reconnects', async t => {
  const app = await setup(t, {
    events: (req, res, attempt, { writeSseHeaders, sseFrame }) => {
      writeSseHeaders(res);
      res.write(sseFrame('price', report({ active_viewers: attempt })));
      // No subsequent ping/price/news frames sent on attempt 1.
    },
  });
  await text(app.page, 'status', 'LIVE');
  await text(app.page, 'viewers', '1');
  await tick(app.page, 35500);
  await text(app.page, 'status', 'OFFLINE');
  await app.waitForNoActiveStreams();
  await tick(app.page, 5100);
  await text(app.page, 'status', 'LIVE');
  await text(app.page, 'viewers', '2');
  assert.equal(app.maxStreams(), 1);
});

test('initially hidden page opens zero streams until visible', async t => {
  const app = await setup(t, { init: () => { window.testHidden = true; } });
  await text(app.page, 'status', 'IDLE');
  await tick(app.page, 20000);
  assert.equal(app.streams(), 0);
  assert.equal(app.prices(), 0);
  await app.page.evaluate(() => window.changeVisibility(false));
  await text(app.page, 'status', 'LIVE');
  assert.equal(app.streams(), 1);
  assert.equal(app.activeStreams(), 1);
});

for (const transition of ['visibilitychange', 'pagehide']) {
  test(`${transition} closes the active SSE stream immediately and resumes once when shown`, async t => {
    const app = await setup(t, {
      initialNews: attempt => ({ items: newsFeed(`Headline ${attempt}`), stale: false, refreshing: false }),
    });
    await text(app.page, 'status', 'LIVE');
    await text(app.page, 'feed-list', 'Headline 1');
    assert.equal(app.activeStreams(), 1);

    await app.page.evaluate(tr => {
      if (tr === 'visibilitychange') window.changeVisibility(true);
      else window.dispatchEvent(new Event('pagehide'));
    }, transition);
    await text(app.page, 'status', 'IDLE');
    await app.waitForNoActiveStreams();

    await tick(app.page, 20000);
    assert.equal(app.streams(), 1, 'hidden tab must never reconnect in background');

    await app.page.evaluate(tr => {
      if (tr === 'visibilitychange') { window.changeVisibility(false); window.changeVisibility(false); }
      else { window.dispatchEvent(new Event('pageshow')); window.dispatchEvent(new Event('pageshow')); }
    }, transition);
    await text(app.page, 'status', 'LIVE');
    await text(app.page, 'feed-list', 'Headline 2');
    assert.equal(app.streams(), 2);
    assert.equal(app.activeStreams(), 1);
    assert.equal(app.maxStreams(), 1);
  });
}

test('rapid hide/show and pagehide/pageshow churn preserves single stream ownership', async t => {
  const app = await setup(t);
  await text(app.page, 'status', 'LIVE');
  await app.page.evaluate(() => {
    for (let i = 0; i < 5; i++) { window.changeVisibility(true); window.changeVisibility(false); }
    window.dispatchEvent(new Event('pagehide'));
    window.dispatchEvent(new Event('pageshow'));
  });
  await text(app.page, 'status', 'LIVE');
  await tick(app.page, 5500);
  assert.equal(app.activeStreams(), 1);
});

test('multiple tabs and denied storage/crypto still hold independent RAII SSE viewer streams', async t => {
  const app = await setup(t, {
    init: () => {
      Object.defineProperty(window, 'sessionStorage', { get() { throw new Error('Storage denied'); } });
      Object.defineProperty(crypto, 'randomUUID', { value: undefined });
      Object.defineProperty(crypto, 'getRandomValues', { value: undefined });
    },
  });
  await text(app.page, 'status', 'LIVE');
  const other = await app.context.newPage();
  await other.goto(app.origin);
  await text(other, 'status', 'LIVE');
  assert.equal(app.activeStreams(), 2);
  await other.close();
  for (let i = 0; app.activeStreams() !== 1 && i < 200; i++) await new Promise(r => setTimeout(r, 10));
  assert.equal(app.activeStreams(), 1);
});

test('missing EventSource falls back cleanly to bounded GET /api/price and /api/news', async t => {
  const app = await setup(t, {
    init: () => { window.EventSource = undefined; },
    news: (req, res) => {
      res.writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
      res.end(JSON.stringify({ items: newsFeed('Fallback headline'), stale: false, refreshing: false }));
    },
  });
  await text(app.page, 'status', 'LIVE');
  await text(app.page, 'feed-list', 'Fallback headline');
  assert.equal(app.streams(), 0);
  assert.equal(app.prices(), 1);
  assert.equal(app.newsRequests(), 1);
  await tick(app.page, 5100);
  for (let i = 0; app.prices() < 2 && i < 100; i++) await new Promise(r => setTimeout(r, 10));
  assert.equal(app.prices(), 2);
});

test('missing both EventSource and AbortController enters explicit UNSUPPORTED state without requests', async t => {
  const app = await setup(t, {
    init: () => {
      window.EventSource = undefined;
      window.AbortController = undefined;
    },
  });
  await text(app.page, 'status', 'UNSUPPORTED');
  assert.equal(app.streams(), 0);
  assert.equal(app.prices(), 0);
  assert.equal(app.newsRequests(), 0);
});

test('reduced motion responds to preference changes and hidden pages pause effects', async t => {
  const { page } = await setup(t, { reducedMotion: 'reduce' });
  await text(page, 'status', 'LIVE');
  const animation = () => page.locator('#status').evaluate(el => getComputedStyle(el, '::before').animationName);
  assert.equal(await animation(), 'none');
  await page.emulateMedia({ reducedMotion: 'no-preference' });
  assert.equal(await animation(), 'status-pulse');
  await page.evaluate(() => window.changeVisibility(true));
  assert.equal(await page.locator('#status').evaluate(el => getComputedStyle(el, '::before').animationPlayState), 'paused');
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.evaluate(() => window.changeVisibility(false));
  assert.equal(await animation(), 'none');
});

test('narrow viewport and long provider errors do not overflow', async t => {
  const data = report();
  data.provider_health[0].last_attempt = { outcome: 'failure', error: { message: 'LongError'.repeat(80) } };
  data.sources[0].source = 'LongProvider'.repeat(30);
  const { page } = await setup(t, { viewport: { width: 320, height: 800 }, initialPrice: data });
  await text(page, 'sources', 'LongError');
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  if (process.env.BTC_SCREENSHOT_DIR) await page.screenshot({ path: `${process.env.BTC_SCREENSHOT_DIR}/narrow.png`, fullPage: true });
});

test('Bitcoin.com RSS renders safe links inside Feed activity and respects pause controls', async t => {
  const items = [
    { title: 'Bitcoin <img src=x onerror=alert(1)>', link: 'https://news.bitcoin.com/example/', pub_date: 'Mon, 21 Sep 2026 12:00:00 GMT' },
    { title: 'Unsafe link', link: 'javascript:alert(1)' },
  ];
  const { page } = await setup(t, { reducedMotion: 'reduce', initialNews: { items, stale: false, refreshing: false } });
  await text(page, 'feed-list', 'Bitcoin <img');
  assert.equal(await page.locator('.session #feed-list a').count(), 1);
  assert.equal(await page.locator('#feed-list img').count(), 0);
  assert.equal(await page.locator('#feed-list a').getAttribute('href'), 'https://news.bitcoin.com/example/');
  await text(page, 'feed-toggle', 'Resume scrolling');
  await page.locator('#feed-toggle').click();
  await text(page, 'feed-toggle', 'Pause scrolling');
  await page.locator('#feed-toggle').click();
  assert.equal(await page.locator('#feed-toggle').getAttribute('aria-pressed'), 'true');
});

test('RSS failure or malformed news event leaves price dashboard LIVE and recovers on push', async t => {
  const app = await setup(t, {
    events: (req, res, attempt, { writeSseHeaders, sseFrame }) => {
      writeSseHeaders(res);
      res.write(sseFrame('price', report()));
      res.write('event: news\ndata: {malformed\n\n');
    },
  });
  await text(app.page, 'feed-status', 'temporarily unavailable');
  await text(app.page, 'status', 'LIVE');

  app.pushNews({ items: newsFeed('Recovered RSS headline'), stale: false, refreshing: false });
  await text(app.page, 'feed-list', 'Recovered RSS headline');
  await text(app.page, 'feed-status', 'Updates every 5 minutes');
  assert.equal(app.streams(), 1);
});

test('RSS retains previous headlines when pushed news marks cache refreshing or stale', async t => {
  const app = await setup(t, {
    initialNews: { items: newsFeed('Cached headline'), stale: false, refreshing: true },
  });
  await text(app.page, 'feed-list', 'Cached headline');
  await text(app.page, 'feed-status', 'Refreshing cached');

  app.pushNews({ items: null, stale: true, refreshing: false });
  await text(app.page, 'feed-status', 'Showing previous headlines');
  await text(app.page, 'feed-list', 'Cached headline');

  app.pushNews({ items: newsFeed('Updated headline'), stale: false, refreshing: false });
  await text(app.page, 'feed-list', 'Updated headline');
  await text(app.page, 'feed-status', 'Updates every 5 minutes');
});

test('RSS scrolls automatically and pauses when requested', async t => {
  const items = Array.from({ length: 10 }, (_, i) => ({ title: `Bitcoin headline ${i}`, link: `https://news.bitcoin.com/story-${i}/` }));
  const { page } = await setup(t, { initialNews: { items, stale: false, refreshing: false } });
  await text(page, 'feed-list', 'Bitcoin headline 9');
  await tick(page, 1000);
  const top = await page.locator('#feed-window').evaluate(el => el.scrollTop);
  assert.ok(top > 0);
  await page.locator('#feed-toggle').click();
  const pausedTop = await page.locator('#feed-window').evaluate(el => el.scrollTop);
  await tick(page, 1000);
  assert.equal(await page.locator('#feed-window').evaluate(el => el.scrollTop), pausedTop);
});

for (const interruption of ['pause', 'hidden', 'hover', 'focus', 'manual', 'reduced-motion']) {
  test(`RSS bottom dwell restarts after ${interruption}`, async t => {
    const items = Array.from({ length: 10 }, (_, i) => ({ title: `Bitcoin headline ${i}`, link: `https://news.bitcoin.com/story-${i}/` }));
    const { page } = await setup(t, { initialNews: { items, stale: false, refreshing: false } });
    await text(page, 'feed-list', 'Bitcoin headline 9');
    const feed = page.locator('#feed-window');
    await feed.evaluate(el => { el.scrollTop = el.scrollHeight; });
    await tick(page, 100);
    const bottom = await feed.evaluate(el => el.scrollTop);
    assert.ok(bottom > 0);
    if (interruption === 'hidden') await page.evaluate(() => window.changeVisibility(true));
    else if (interruption === 'hover') await feed.dispatchEvent('mouseenter');
    else if (interruption === 'focus') await feed.focus();
    else if (interruption === 'manual') await feed.dispatchEvent('wheel');
    else if (interruption === 'reduced-motion') {
      await page.emulateMedia({ reducedMotion: 'reduce' });
      await text(page, 'feed-toggle', 'Resume scrolling');
    } else await page.locator('#feed-toggle').click();
    await tick(page, 4000);
    assert.equal(await feed.evaluate(el => el.scrollTop), bottom);
    if (interruption === 'hidden') {
      await page.evaluate(() => window.changeVisibility(false));
      await feed.evaluate(el => { el.scrollTop = el.scrollHeight; });
    } else if (interruption === 'hover') await feed.dispatchEvent('mouseleave');
    else if (interruption === 'focus') await feed.evaluate(el => el.blur());
    else if (interruption === 'reduced-motion') {
      await page.emulateMedia({ reducedMotion: 'no-preference' });
      await text(page, 'feed-toggle', 'Pause scrolling');
    } else await page.locator('#feed-toggle').click();
    await tick(page, 100);
    assert.equal(await feed.evaluate(el => el.scrollTop), bottom, 'resuming starts a new bottom dwell');
    await tick(page, 2700);
    assert.equal(await feed.evaluate(el => el.scrollTop), bottom, 'retain a full three-second dwell');
    await tick(page, 400);
    assert.ok(await feed.evaluate(el => el.scrollTop) < bottom, 'wrap after the new dwell');
  });
}

test('a deployment bypasses legacy cached JavaScript and CSS', async t => {
  const html = await readFile(new URL('../../src/ui.html', import.meta.url));
  const js = await readFile(new URL('../../src/dashboard.js', import.meta.url));
  const css = await readFile(new URL('../../src/dashboard.css', import.meta.url));
  const open = new Set();
  const fixture = createServer((req, res) => {
    const url = new URL(req.url, 'http://localhost');
    if (url.pathname === '/api/events') {
      open.add(res);
      res.on('close', () => open.delete(res));
      res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
      res.write(sseFrame('price', report()));
      res.write(sseFrame('news', { stale: false, refreshing: false, items: [{ title: 'Fresh RSS headline', link: 'https://news.bitcoin.com/example/' }] }));
      return;
    }
    let body, type = 'text/html', cache = 'no-cache';
    if (url.pathname === '/warm') {
      body = '<link rel="stylesheet" href="/assets/dashboard.css?v=2.9.2"><script src="/assets/dashboard.js?v=2.9.2"></script>';
    } else if (url.pathname === '/assets/dashboard.js') {
      type = 'text/javascript';
      body = url.search && url.searchParams.get('v') !== '2.9.2' ? js : 'window.legacyDashboard = true;';
      cache = url.search && url.searchParams.get('v') !== '2.9.2' ? 'no-cache' : 'public, max-age=31536000';
    } else if (url.pathname === '/assets/dashboard.css') {
      type = 'text/css';
      body = url.search && url.searchParams.get('v') !== '2.9.2' ? css : '.feed-window { height: 0px; }';
      cache = url.search && url.searchParams.get('v') !== '2.9.2' ? 'no-cache' : 'public, max-age=31536000';
    } else body = html;
    res.writeHead(200, { 'Content-Type': type, 'Cache-Control': cache });
    res.end(body);
  });
  await new Promise(resolve => fixture.listen(0, '127.0.0.1', resolve));
  const context = await browser.newContext();
  t.after(async () => {
    await context.close();
    for (const res of open) res.destroy();
    fixture.closeAllConnections();
    await new Promise(resolve => fixture.close(resolve));
  });
  const page = await context.newPage();
  const origin = `http://127.0.0.1:${fixture.address().port}`;
  await page.goto(origin + '/warm');
  assert.equal(await page.evaluate(() => window.legacyDashboard), true);
  await page.goto(origin);
  await text(page, 'feed-list', 'Fresh RSS headline');
  assert.equal(await page.evaluate(() => window.legacyDashboard), undefined);
  assert.equal(await page.locator('#feed-window').evaluate(el => getComputedStyle(el).height), '180px');
});

test('hashed immutable assets serve matching versions across a release transition', async t => {
  const html = await readFile(new URL('../../src/ui.html', import.meta.url), 'utf8');
  const js = await readFile(new URL('../../src/dashboard.js', import.meta.url), 'utf8');
  const css = await readFile(new URL('../../src/dashboard.css', import.meta.url), 'utf8');
  const oldCss = '/assets/dashboard.aaaaaaaaaaaaaaaa.css';
  const oldJs = '/assets/dashboard.bbbbbbbbbbbbbbbb.js';
  const newCss = '/assets/dashboard.cccccccccccccccc.css';
  const newJs = '/assets/dashboard.dddddddddddddddd.js';
  const renderHtml = (cssUrl, jsUrl) => html
    .replace('/assets/dashboard.css?v=2.10.1', cssUrl)
    .replace('/assets/dashboard.js?v=2.10.0', jsUrl);
  let release = 1;
  const open = new Set();
  const fixture = createServer((req, res) => {
    const url = new URL(req.url, 'http://localhost');
    if (url.pathname === '/api/events') {
      open.add(res);
      res.on('close', () => open.delete(res));
      res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
      res.write(sseFrame('price', report()));
      res.write(sseFrame('news', { stale: false, refreshing: false, items: [{ title: 'Hashed asset headline', link: 'https://news.bitcoin.com/example/' }] }));
      return;
    }
    if (url.pathname === oldCss || url.pathname === newCss) {
      res.writeHead(200, { 'Content-Type': 'text/css; charset=utf-8', 'Cache-Control': 'public, max-age=31536000, immutable' });
      res.end(css);
    } else if (url.pathname === oldJs) {
      res.writeHead(200, { 'Content-Type': 'text/javascript; charset=utf-8', 'Cache-Control': 'public, max-age=31536000, immutable' });
      res.end('window.releaseTag = "v1";\n' + js);
    } else if (url.pathname === newJs) {
      res.writeHead(200, { 'Content-Type': 'text/javascript; charset=utf-8', 'Cache-Control': 'public, max-age=31536000, immutable' });
      res.end('window.releaseTag = "v2";\n' + js);
    } else if (url.pathname.startsWith('/assets/')) {
      res.writeHead(404, { 'Cache-Control': 'no-store' });
      res.end();
    } else {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
      res.end(release === 1 ? renderHtml(oldCss, oldJs) : renderHtml(newCss, newJs));
    }
  });
  await new Promise(resolve => fixture.listen(0, '127.0.0.1', resolve));
  const context = await browser.newContext();
  t.after(async () => {
    await context.close();
    for (const res of open) res.destroy();
    fixture.closeAllConnections();
    await new Promise(resolve => fixture.close(resolve));
  });
  const origin = `http://127.0.0.1:${fixture.address().port}`;
  const oldPage = await context.newPage();
  await oldPage.goto(origin);
  await text(oldPage, 'status', 'LIVE');
  assert.equal(await oldPage.evaluate(() => window.releaseTag), 'v1');
  release = 2;
  const newPage = await context.newPage();
  await newPage.goto(origin);
  await text(newPage, 'status', 'LIVE');
  assert.equal(await newPage.evaluate(() => window.releaseTag), 'v2');
  assert.equal(await oldPage.evaluate(() => window.releaseTag), 'v1');
});

test('SSR initial-state hydrates live price and headlines under strict CSP without redundant news fetch', async t => {
  const html = await readFile(new URL('../../src/ui.html', import.meta.url), 'utf8');
  const js = await readFile(new URL('../../src/dashboard.js', import.meta.url), 'utf8');
  const css = await readFile(new URL('../../src/dashboard.css', import.meta.url), 'utf8');
  const boot = {
    price: report(),
    news: { items: [{ title: 'SSR Headline <img src=x onerror=alert(1)>', link: 'https://news.bitcoin.com/ssr/' }], stale: false, refreshing: false },
  };
  const ssrHtml = html
    .replace('<span class="status-pill" id="status" role="status" aria-live="polite" aria-atomic="true">Connecting</span>',
      '<span class="status-pill" id="status" role="status" aria-live="polite" aria-atomic="true">LIVE</span>')
    .replace('<p class="hero-price" id="avg">Loading...</p>', '<p class="hero-price" id="avg">$100\u2009150.00</p>')
    .replace('<script src="/assets/dashboard.js?v=2.10.0" defer></script>',
      `<script id="initial-state" type="application/json">${JSON.stringify(boot).replace(/<\//g, '<\\/')}</script>\n<script src="/assets/dashboard.js?v=2.10.0" defer></script>`);
  let newsFetches = 0, priceFetches = 0;
  const open = new Set();
  const fixture = createServer((req, res) => {
    const url = new URL(req.url, 'http://localhost');
    const hdr = { 'Content-Security-Policy': cspPolicy };
    if (url.pathname === '/api/events') {
      open.add(res);
      res.on('close', () => open.delete(res));
      res.writeHead(200, { ...hdr, 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
      res.write(sseFrame('price', report({ active_viewers: 3 })));
      res.write(sseFrame('news', boot.news));
    } else if (url.pathname === '/assets/dashboard.css') {
      res.writeHead(200, { ...hdr, 'Content-Type': 'text/css; charset=utf-8' });
      res.end(css);
    } else if (url.pathname === '/assets/dashboard.js') {
      res.writeHead(200, { ...hdr, 'Content-Type': 'text/javascript; charset=utf-8' });
      res.end(js);
    } else if (url.pathname === '/api/news') {
      newsFetches++;
      res.writeHead(200, { ...hdr, 'Content-Type': 'application/json' });
      res.end(JSON.stringify(boot.news));
    } else if (url.pathname === '/api/price') {
      priceFetches++;
      res.writeHead(200, { ...hdr, 'Content-Type': 'application/json' });
      res.end(JSON.stringify(report({ active_viewers: 3 })));
    } else {
      res.writeHead(200, { ...hdr, 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
      res.end(ssrHtml);
    }
  });
  await new Promise(resolve => fixture.listen(0, '127.0.0.1', resolve));
  const context = await browser.newContext();
  t.after(async () => {
    await context.close();
    for (const res of open) res.destroy();
    fixture.closeAllConnections();
    await new Promise(resolve => fixture.close(resolve));
  });
  const page = await context.newPage();
  const cspErrors = [];
  page.on('pageerror', e => cspErrors.push(e.message));
  page.on('console', m => { if (m.type() === 'error') cspErrors.push(m.text()); });
  await page.goto(`http://127.0.0.1:${fixture.address().port}/`);
  await text(page, 'status', 'LIVE');
  await text(page, 'viewers', '3');
  await text(page, 'feed-list', 'SSR Headline <img');
  assert.equal(await page.locator('#feed-list img').count(), 0);
  assert.equal(newsFetches, 0, 'SSE + SSR must skip separate /api/news fetch');
  assert.equal(priceFetches, 0, 'SSE + SSR must skip separate /api/price fetch');
  assert.deepEqual(cspErrors, [], 'strict CSP must report zero errors on inert JSON boot block and EventSource');
});

for (const [label, randVal, expectedMin, expectedMax] of [
  ['low bound (1000ms)', 0.0, 950, 1050],
  ['high bound (~4996ms)', 0.999, 4900, 5050],
]) {
  test(`failed SSE stream reconnects apply bounded jitter: ${label}`, async t => {
    const app = await setup(t, {
      init: r => { Math.random = () => r; },
      initArg: randVal,
      events: (req, res, attempt, { writeSseHeaders, sseFrame }) => {
        if (attempt === 1) {
          res.writeHead(503, { 'Content-Type': 'application/json' });
          res.end('{}');
          return;
        }
        writeSseHeaders(res);
        res.write(sseFrame('price', report()));
      },
    });
    await text(app.page, 'status', 'OFFLINE');
    assert.equal(app.streams(), 1);
    await tick(app.page, expectedMin);
    assert.equal(app.streams(), 1, 'reconnect must wait at least the jittered lower bound');
    await tick(app.page, expectedMax - expectedMin);
    await text(app.page, 'status', 'LIVE');
    assert.equal(app.streams(), 2);
  });
}
