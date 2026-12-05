(() => {
  "use strict";
  const el = Object.fromEntries(["avg", "spread", "updated", "viewers", "status", "note", "sources", "warnings", "coverage"]
    .map(id => [id, document.getElementById(id)]));
  const fmt = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 2 });
  const priceText = value => fmt.format(value).replace(/,/g, "\u2009");
  const workers = {
    presence: { busy: false, timer: null, controller: null, timeout: 3000 },
    price: { busy: false, timer: null, controller: null, timeout: 8000 },
  };
  let sessionId, running = false, generation = 0, ageTimer = null;
  let lastData = null, receivedAt = 0, ageStartedAt = 0, priceError = "", presenceError = "";
  let coldRetries = 0;
  const COLD_RETRY_DELAYS = [250, 500, 1000];
  const nextColdDelay = () => COLD_RETRY_DELAYS[Math.min(coldRetries++, COLD_RETRY_DELAYS.length - 1)];
  // Desynchronize retries after overload/transport failures across a bounded 1-5s window.
  const retryJitterMs = () => 1000 + Math.floor(Math.random() * 4000);
  let nextPriceRequest = 0, appliedPriceRequest = 0;
  let inactiveController = null;

  function status(label) {
    // Only changes are announced by role=status, never routine heartbeats.
    if (el.status.textContent !== label) el.status.textContent = label;
    el.status.classList.toggle("status-bad", ["OFFLINE", "UNAVAILABLE", "UNSUPPORTED"].includes(label));
    el.status.classList.toggle("status-warn", ["IDLE", "DEGRADED", "STALE"].includes(label));
  }

  function node(tag, className, text) {
    const element = document.createElement(tag);
    element.className = className;
    element.textContent = text;
    return element;
  }

  function createSession() {
    // A new identity per document avoids copied sessionStorage identities in
    // duplicated/opener tabs. No storage capability is needed or accessed.
    const crypto = globalThis.crypto;
    if (typeof crypto?.randomUUID === "function") {
      try { return crypto.randomUUID(); } catch { /* Try random bytes below. */ }
    }
    if (typeof crypto?.getRandomValues === "function") {
      return Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, "0")).join("");
    }
    throw new Error("Secure random identifiers are unavailable.");
  }

  function validate(data) {
    const finite = value => typeof value === "number" && Number.isFinite(value);
    if (!data || !["LIVE", "DEGRADED", "STALE", "UNAVAILABLE"].includes(data.status)
      || !Array.isArray(data.sources) || !Array.isArray(data.provider_health)
      || !Array.isArray(data.warnings) || !Array.isArray(data.coverage?.contributing_sources)
      || !Number.isInteger(data.coverage.configured_source_count) || data.coverage.configured_source_count < 1
      || !finite(data.source_max_age_seconds) || data.source_max_age_seconds <= 0
      || !finite(data.evaluated_at_unix)
      || new Set(data.coverage.contributing_sources).size !== data.coverage.contributing_sources.length
      || !data.coverage.contributing_sources.every(name => typeof name === "string")
      || data.coverage.contributing_sources.length > data.coverage.configured_source_count
      || !data.sources.every(source => typeof source.source === "string" && finite(source.price_usd) && source.price_usd > 0
        && ["fresh", "stale", "future", "unknown"].includes(source.freshness)
        && (source.age_seconds === null || (finite(source.age_seconds) && source.age_seconds >= 0))
        && (source.freshness !== "fresh" || source.age_seconds !== null))
      || !data.provider_health.every(health => typeof health.source === "string" && health.last_attempt
        && ["unknown", "success", "failure"].includes(health.last_attempt.outcome))) {
      throw new Error("Invalid price response");
    }
    return data;
  }

  function render() {
    if (!running) return;
    const warnings = [];
    if (priceError) warnings.push(priceError);
    if (presenceError) warnings.push(presenceError);
    if (!lastData) {
      status(priceError ? "OFFLINE" : presenceError ? "DEGRADED" : "Connecting");
      if (priceError) el.avg.textContent = "Unavailable";
      el.avg.classList.remove("hero-price--stale");
      el.note.textContent = warnings.length ? "Connection interrupted. Retrying automatically." : "Connecting to the price feed.";
    } else {
      const data = lastData;
      // Server evaluation precedes receipt. Count the whole request duration
      // conservatively, without comparing the browser and server wall clocks.
      // Unknown/future observations never become fresh solely from elapsed time.
      const now = performance.now();
      const elapsed = Math.max(0, Math.floor((now - receivedAt) / 1000));
      const ageElapsed = Math.max(0, Math.floor((now - ageStartedAt) / 1000));
      const sources = data.sources.map(source => ({ ...source,
        age: source.age_seconds === null ? null : source.age_seconds + ageElapsed,
        currentFreshness: source.freshness === "fresh" && source.age_seconds + ageElapsed >= data.source_max_age_seconds
          ? "stale" : source.freshness,
      }));
      const contributors = data.coverage.contributing_sources.map(name => sources
        .filter(source => source.source === name && source.currentFreshness === "fresh")
        .sort((a, b) => a.age - b.age)[0]).filter(Boolean);
      const count = contributors.length;
      let label = data.status;
      if (sources.length && !count) label = "STALE";
      else if (label === "LIVE" && count < data.coverage.configured_source_count) label = "DEGRADED";
      if (priceError) label = "OFFLINE";
      else if (presenceError && label === "LIVE") label = "DEGRADED";
      status(label);
      let mean = null;
      contributors.forEach((source, index) => { mean = index ? mean + (source.price_usd - mean) / (index + 1) : source.price_usd; });
      // When no fresh quotes qualify, compute a dimmed last-stored indicative
      // average from retained stale configured-provider quotes only (never
      // unknown/future or unrecognized legacy rows) so waking from idle avoids
      // flashing "Unavailable" while keeping the freshness state explicit.
      const configured = data.provider_health.map(health => health.source);
      const retained = count ? [] : configured.map(name => sources
        .filter(source => source.source === name && source.currentFreshness === "stale")
        .sort((a, b) => (a.age ?? Infinity) - (b.age ?? Infinity))[0]).filter(Boolean);
      let retainedMean = null;
      retained.forEach((source, index) => { retainedMean = index ? retainedMean + (source.price_usd - retainedMean) / (index + 1) : source.price_usd; });
      const showingRetained = mean === null && retainedMean !== null;
      const waitingInitial = mean === null && retainedMean === null && data.refreshing === true && !priceError;
      el.avg.textContent = mean !== null ? priceText(mean)
        : showingRetained ? priceText(retainedMean)
        : waitingInitial ? "Loading..."
        : "Unavailable";
      el.avg.classList.toggle("hero-price--stale", showingRetained);
      el.spread.textContent = count ? priceText(Math.max(...contributors.map(s => s.price_usd)) - Math.min(...contributors.map(s => s.price_usd))) : "-";
      el.coverage.textContent = count
        ? `${count} of ${data.coverage.configured_source_count} sources contribute · Fresh for less than ${data.source_max_age_seconds}s`
        : showingRetained
          ? `0 of ${data.coverage.configured_source_count} sources fresh · ${data.refreshing === true ? "Showing last stored average while updating…" : "Last stored average (stale)"}`
          : `0 of ${data.coverage.configured_source_count} sources contribute · Fresh for less than ${data.source_max_age_seconds}s`;
      el.viewers.textContent = String(data.active_viewers ?? 0);
      const times = sources.map(source => source.last_success_at_unix).filter(time => Number.isFinite(time) && time <= data.evaluated_at_unix);
      el.updated.textContent = times.length ? new Date(Math.max(...times) * 1000).toLocaleString() : "Unknown";
      el.note.textContent = priceError
        ? `Connection interrupted. Retaining last received quotes; report received ${elapsed}s ago. Retrying automatically.`
        : presenceError ? "Viewer heartbeat failed. Displaying available quotes while retrying."
        : showingRetained
          ? (data.refreshing === true
            ? "Refreshing latest quotes. Showing last stored average and quotes until fresh quotes arrive."
            : "No fresh quotes qualify for the live average. Showing last stored average and quotes with their ages.")
        : waitingInitial ? "Fetching initial quotes from providers…"
        : !count ? "No fresh quotes qualify for the average. Retained quotes are shown with their ages."
        : `Showing ${count} contributing sources. Ages include request time and advance between updates.`;
      el.sources.replaceChildren();
      const names = [...new Set([...sources.map(source => source.source), ...data.provider_health.map(health => health.source)])];
      for (const name of names) {
        const source = sources.filter(source => source.source === name).sort((a, b) => (a.age ?? Infinity) - (b.age ?? Infinity))[0];
        const health = data.provider_health.find(health => health.source === name)?.last_attempt;
        const article = node("article", "source-card", "");
        const surface = node("div", "panel source-card__surface", "");
        surface.append(node("h3", "label", name), node("p", "value", source ? priceText(source.price_usd) : "No quote"));
        surface.append(node("p", "source-unit", source ? `USD / BTC · ${String(source.quote_kind ?? "unknown").replace(/_/g, " ")}` : "Waiting for a successful quote"));
        surface.append(node("p", "source-detail", source
          ? (source.age === null ? "Age unknown" : `${source.age}s`) : "Age unknown"));
        if (health?.outcome === "failure") surface.append(node("p", "source-error", `Latest attempt failed: ${health.error?.message ?? "Provider request failed"}`));
        else if (health?.outcome !== "success") surface.append(node("p", "source-detail", "Latest attempt unknown"));
        article.append(surface);
        el.sources.append(article);
      }
      if (!names.length) el.sources.append(node("p", "empty-state", "No provider quotes available. Retrying automatically."));
      warnings.push(...data.warnings.map(String));
    }
    // Avoid repeated live-region announcements; only the badge is live.
    el.warnings.replaceChildren(...(warnings.length ? warnings : ["None"]).map(text => node("li", "", text)));
  }

  function receivePrice(data, request, requestedAt) {
    // Startup presence and the independent GET worker can overlap on resume.
    // An earlier request must not replace a later request's accepted report.
    if (request < appliedPriceRequest) return;
    validate(data);
    appliedPriceRequest = request;
    // An unavailable response cannot erase previously received quotes.
    if (data.status === "UNAVAILABLE" && lastData?.sources.length) {
      priceError = "Price service unavailable; retained quotes may be out of date.";
    } else {
      lastData = data;
      receivedAt = performance.now();
      ageStartedAt = requestedAt;
      priceError = "";
      if (data.sources.length > 0) coldRetries = 0;
    }
  }

  async function poll(kind, includePrice = false) {
    const worker = workers[kind];
    if (!running || worker.busy) return;
    clearTimeout(worker.timer);
    worker.timer = null;
    worker.busy = true;
    const owner = generation;
    const requestedAt = performance.now();
    const priceRequest = kind === "price" || includePrice ? ++nextPriceRequest : null;
    const controller = new AbortController();
    worker.controller = controller;
    const deadline = setTimeout(() => controller.abort(), worker.timeout);
    let startupPriceDelay = null;
    let failed = false;
    try {
      const response = await fetch(kind === "price" ? "/api/price" : "/api/presence", kind === "price"
        ? { signal: controller.signal, cache: "no-store" }
        : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ session_id: sessionId, active: true, ...(includePrice ? { include_price: true } : {}) }), signal: controller.signal });
      if (kind === "presence") {
        if (!response.ok) throw new Error("Heartbeat rejected");
        // Consume the body within the same deadline so slow bodies cannot leak requests.
        const body = await response.text();
        if (running && owner === generation) {
          presenceError = "";
          if (includePrice) {
            // Older servers omit price; fall back to the normal bounded GET.
            const data = JSON.parse(body);
            if (data.price) {
              try {
                receivePrice(data.price, priceRequest, requestedAt);
                startupPriceDelay = data.price.refreshing === true
                  ? (data.price.sources.length === 0 ? nextColdDelay() : 1000)
                  : 5000;
              } catch {
                if (priceRequest >= appliedPriceRequest) priceError = "Startup price unavailable. Retrying automatically.";
              }
            }
          }
        }
      } else {
        if (!response.ok && response.status !== 503) throw new Error("Price request rejected");
        const data = validate(await response.json());
        if (response.status === 503 && data.status !== "UNAVAILABLE") throw new Error("Invalid unavailable response");
        if (running && owner === generation) {
          receivePrice(data, priceRequest, requestedAt);
        }
      }
    } catch {
      failed = true;
      if (running && owner === generation) {
        if (kind === "presence") presenceError = "Viewer heartbeat unavailable. Retrying automatically.";
        else if (priceRequest >= appliedPriceRequest) priceError = "Price update unavailable; retained quotes may be out of date. Retrying automatically.";
      }
    } finally {
      // Header-only rejection still owns a live response body. Cancel it before
      // releasing this worker, including when no body was needed or consumed.
      controller.abort();
      clearTimeout(deadline);
      worker.controller = null;
      worker.busy = false;
      if (running) {
        render();
        const nextDelay = owner !== generation ? 0
          : failed ? retryJitterMs()
          : kind === "price" && !priceError && lastData?.refreshing === true && lastData.coverage.fresh_source_count === 0
            ? (lastData.sources.length === 0 ? nextColdDelay() : 1000)
          : 5000;
        worker.timer = setTimeout(() => poll(kind), nextDelay);
      }
    }
    return startupPriceDelay;
  }

  function inactivePresence() {
    if (!sessionId || inactiveController) return;
    const payload = JSON.stringify({ session_id: sessionId, active: false });
    try {
      if (typeof navigator.sendBeacon === "function" && navigator.sendBeacon("/api/presence", new Blob([payload], { type: "application/json" }))) return;
    } catch { /* A rejected beacon uses a bounded keepalive request. */ }
    const controller = new AbortController();
    inactiveController = controller;
    const deadline = setTimeout(() => controller.abort(), 3000);
    fetch("/api/presence", { method: "POST", headers: { "Content-Type": "application/json" }, body: payload, keepalive: true, signal: controller.signal })
      .catch(() => {}).finally(() => {
        // Delivery needs only headers, so do not leave an unread body running.
        controller.abort();
        clearTimeout(deadline);
        inactiveController = null;
      });
  }

  function start() {
    document.documentElement.classList.toggle("page-hidden", document.hidden);
    if (running || document.hidden || !sessionId) return;
    running = true;
    generation++;
    render();
    const owner = generation;
    // Registration returns the cached price without a second network round trip.
    // Subsequent heartbeats and prices keep independent, nonoverlapping loops.
    poll("presence", true).then(delay => {
      if (!running || owner !== generation || workers.price.busy || workers.price.timer !== null) return;
      if (delay == null) poll("price");
      else workers.price.timer = setTimeout(() => poll("price"), delay);
    });
    ageTimer = setInterval(render, 1000);
  }

  function stop() {
    document.documentElement.classList.add("page-hidden");
    if (!running) return;
    running = false;
    coldRetries = 0;
    generation++;
    clearInterval(ageTimer);
    ageTimer = null;
    for (const worker of Object.values(workers)) {
      clearTimeout(worker.timer);
      worker.timer = null;
      worker.controller?.abort();
    }
    inactivePresence();
    status("IDLE");
    el.note.textContent = "Tracking paused while this page is hidden. Quotes will be checked when you return.";
  }

  try {
    const bootEl = document.getElementById("initial-state");
    if (bootEl?.textContent) {
      const boot = JSON.parse(bootEl.textContent);
      if (boot?.price) {
        try { receivePrice(boot.price, 0, performance.now()); } catch { /* Wait for live fetch. */ }
      }
    }
  } catch { /* Ignore malformed SSR state. */ }

  try {
    if (typeof fetch !== "function" || typeof AbortController !== "function") throw new Error("Bounded requests unavailable");
    sessionId = createSession();
    document.addEventListener("visibilitychange", () => document.hidden ? stop() : start());
    window.addEventListener("pagehide", stop);
    window.addEventListener("pageshow", start);
    if (document.hidden) {
      document.documentElement.classList.add("page-hidden");
      status("IDLE");
      el.note.textContent = "Open this tab to start price tracking.";
    } else start();
  } catch {
    status("UNSUPPORTED");
    el.avg.textContent = "Unavailable";
    el.note.textContent = "This browser cannot safely track a viewer session. Use a browser with secure random IDs, fetch, and AbortController support.";
  }
})();

(() => {
  "use strict";
  const feedWindow = document.getElementById("feed-window");
  const feedList = document.getElementById("feed-list");
  const feedStatus = document.getElementById("feed-status");
  const feedToggle = document.getElementById("feed-toggle");
  const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
  let feedPaused = reducedMotion.matches;
  let feedHovered = false;
  let lastFeedKey = null;
  let feedRunning = false;
  let feedGeneration = 0;
  let feedRequest = null;
  let feedNextCheck = 0;
  let feedTimer = null;
  let feedBottomSince = null;
  function updateFeedToggle() {
    feedToggle.textContent = feedPaused ? "Resume scrolling" : "Pause scrolling";
    feedToggle.setAttribute("aria-pressed", String(feedPaused));
  }
  updateFeedToggle();
  feedToggle.addEventListener("click", () => { feedPaused = !feedPaused; feedBottomSince = null; updateFeedToggle(); });
  reducedMotion.addEventListener("change", () => { feedPaused = reducedMotion.matches; feedBottomSince = null; updateFeedToggle(); });
  feedWindow.addEventListener("mouseenter", () => { feedHovered = true; feedBottomSince = null; });
  feedWindow.addEventListener("mouseleave", () => { feedHovered = false; });
  feedWindow.addEventListener("focusin", () => { feedBottomSince = null; });
  // Manual scrolling pauses motion until explicitly resumed.
  for (const event of ["wheel", "touchstart", "pointerdown", "keydown"]) {
    feedWindow.addEventListener(event, () => { feedPaused = true; feedBottomSince = null; updateFeedToggle(); }, { passive: true });
  }
  setInterval(() => {
    if (!feedRunning || feedPaused || feedHovered || document.hidden || feedWindow.matches(":focus-within")
        || feedWindow.scrollHeight <= feedWindow.clientHeight) {
      feedBottomSince = null;
      return;
    }
    if (feedWindow.scrollTop + feedWindow.clientHeight >= feedWindow.scrollHeight - 1) {
      if (feedBottomSince === null) feedBottomSince = performance.now();
      if (performance.now() - feedBottomSince > 3000) { feedWindow.scrollTop = 0; feedBottomSince = null; }
    } else {
      feedBottomSince = null;
      feedWindow.scrollTop += 1;
    }
  }, 50);

  function scheduleFeed() {
    clearTimeout(feedTimer);
    feedTimer = null;
    if (feedRunning && !document.hidden && !feedRequest) {
      feedTimer = setTimeout(refreshFeed, Math.max(0, feedNextCheck - performance.now()));
    }
  }

  function renderFeedItems(items) {
    if (!Array.isArray(items)) return false;
    const feedKey = JSON.stringify(items);
    if (feedKey === lastFeedKey) return true;
    const entries = document.createDocumentFragment();
    const seen = new Set();
    for (const item of items) {
      const title = typeof item?.title === "string" ? item.title.trim() : "";
      let url;
      try { url = new URL(typeof item?.link === "string" ? item.link.trim() : ""); } catch { continue; }
      if (!title || !["https:", "http:"].includes(url.protocol) || seen.has(url.href)) continue;
      seen.add(url.href);
      const li = document.createElement("li");
      const link = document.createElement("a");
      link.href = url.href;
      link.target = "_blank";
      link.rel = "noopener noreferrer";
      link.textContent = title;
      li.append(link);
      if (typeof item.pub_date === "string" && item.pub_date) {
        const date = new Date(item.pub_date);
        if (!Number.isNaN(date.getTime())) {
          const time = document.createElement("time");
          time.dateTime = date.toISOString();
          time.textContent = date.toLocaleString();
          li.append(time);
        }
      }
      entries.append(li);
      if (seen.size >= 30) break;
    }
    if (!seen.size) return false;
    feedList.replaceChildren(entries);
    feedWindow.scrollTop = 0;
    feedBottomSince = null;
    lastFeedKey = feedKey;
    return true;
  }

  function applyFeedStatus(data) {
    feedStatus.textContent = data.refreshing
      ? "Bitcoin.com · Refreshing cached headlines"
      : data.stale
      ? "Bitcoin.com · Cached headlines — refresh temporarily unavailable"
      : "Bitcoin.com · RSS · Updates every 5 minutes";
  }

  async function refreshFeed() {
    if (!feedRunning || document.hidden || feedRequest) return;
    if (performance.now() < feedNextCheck) { scheduleFeed(); return; }
    clearTimeout(feedTimer);
    feedTimer = null;
    const owner = feedGeneration;
    const current = () => feedRunning && !document.hidden && owner === feedGeneration;
    const request = { controller: null, deadline: null };
    feedRequest = request;
    let retryDelay = 300000;
    try {
      request.controller = new AbortController();
      request.deadline = setTimeout(() => request.controller.abort(), 15000);
      const response = await fetch("/api/news", { signal: request.controller.signal });
      if (!current()) return;
      if (request.controller.signal.aborted) throw new Error("RSS request timed out");
      const retryAfter = Number(response.headers.get("Retry-After"));
      if ((response.status === 429 || response.status === 503 || response.ok)
          && Number.isFinite(retryAfter) && retryAfter > 0) {
        retryDelay = Math.min(30, Math.max(1, retryAfter)) * 1000;
      }
      if (!response.ok) throw new Error("RSS unavailable");
      const data = await response.json();
      if (!current()) return;
      if (request.controller.signal.aborted) throw new Error("RSS request timed out");
      if (data.refreshing) retryDelay = 2000;
      if (!renderFeedItems(data.items)) throw new Error("No headlines");
      applyFeedStatus(data);
    } catch {
      if (!current()) return;
      const retry = retryDelay < 300000 ? "retrying shortly" : "retrying in 5 minutes";
      feedStatus.textContent = lastFeedKey
        ? `Bitcoin.com · Showing previous headlines — ${retry}`
        : `Bitcoin news temporarily unavailable — ${retry}`;
    } finally {
      request.controller?.abort();
      clearTimeout(request.deadline);
      feedRequest = null;
      // A cancelled visibility period must not replace the current retry time.
      if (current()) feedNextCheck = performance.now() + retryDelay;
      scheduleFeed();
    }
  }

  function startFeed() {
    if (feedRunning || document.hidden) return;
    feedRunning = true;
    feedGeneration++;
    refreshFeed();
  }

  function stopFeed() {
    if (!feedRunning) return;
    feedRunning = false;
    feedBottomSince = null;
    feedGeneration++;
    clearTimeout(feedTimer);
    feedTimer = null;
    clearTimeout(feedRequest?.deadline);
    // Retain ownership until settlement so rapid restarts cannot overlap work.
    feedRequest?.controller?.abort();
  }

  try {
    const bootEl = document.getElementById("initial-state");
    if (bootEl?.textContent) {
      const boot = JSON.parse(bootEl.textContent);
      if (boot?.news?.items && renderFeedItems(boot.news.items)) {
        applyFeedStatus(boot.news);
        if (!boot.news.stale && !boot.news.refreshing) {
          feedNextCheck = performance.now() + 300000;
        }
      }
    }
  } catch { /* Fall back to /api/news fetch. */ }

  document.addEventListener("visibilitychange", () => document.hidden ? stopFeed() : startFeed());
  window.addEventListener("pagehide", stopFeed);
  window.addEventListener("pageshow", startFeed);
  startFeed();

})();
