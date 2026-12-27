(() => {
  "use strict";
  const el = Object.fromEntries(["avg", "spread", "updated", "viewers", "status", "note", "sources", "warnings", "coverage"]
    .map(id => [id, document.getElementById(id)]));
  const feedWindow = document.getElementById("feed-window");
  const feedList = document.getElementById("feed-list");
  const feedStatus = document.getElementById("feed-status");
  const feedToggle = document.getElementById("feed-toggle");
  const fmt = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 2 });
  const priceText = value => fmt.format(value).replace(/,/g, "\u2009");
  const retryJitterMs = () => 1000 + Math.floor(Math.random() * 4000);

  const hasSse = typeof EventSource === "function";
  const hasFetchFallback = typeof fetch === "function" && typeof AbortController === "function";

  let running = false, generation = 0, ageTimer = null;
  let lastData = null, receivedAt = 0, ageStartedAt = 0, priceError = "";
  let stream = null, connectTimer = null, watchdogTimer = null, reconnectTimer = null;
  const fallback = {
    price: { busy: false, timer: null, controller: null },
    news: { busy: false, timer: null, controller: null, nextCheck: 0 },
  };

  const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
  let feedPaused = reducedMotion.matches;
  let feedHovered = false;
  let lastFeedKey = null;
  let feedBottomSince = null;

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
    if (!lastData) {
      status(priceError ? "OFFLINE" : "Connecting");
      if (priceError) el.avg.textContent = "Unavailable";
      el.avg.classList.remove("hero-price--stale");
      el.note.textContent = warnings.length ? "Connection interrupted. Retrying automatically." : "Connecting to the price feed.";
    } else {
      const data = lastData;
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
      status(label);
      let mean = null;
      contributors.forEach((source, index) => { mean = index ? mean + (source.price_usd - mean) / (index + 1) : source.price_usd; });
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
    el.warnings.replaceChildren(...(warnings.length ? warnings : ["None"]).map(text => node("li", "", text)));
  }

  function applyPrice(data, ageAnchor) {
    validate(data);
    if (data.status === "UNAVAILABLE" && lastData?.sources.length) {
      priceError = "Price service unavailable; retained quotes may be out of date.";
    } else {
      lastData = data;
      receivedAt = performance.now();
      ageStartedAt = ageAnchor;
      priceError = "";
    }
  }

  function updateFeedToggle() {
    feedToggle.textContent = feedPaused ? "Resume scrolling" : "Pause scrolling";
    feedToggle.setAttribute("aria-pressed", String(feedPaused));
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

  function applyNewsObject(data) {
    if (data && renderFeedItems(data.items)) {
      applyFeedStatus(data);
    } else if (data?.refreshing) {
      feedStatus.textContent = lastFeedKey
        ? "Bitcoin.com · Refreshing cached headlines"
        : "Bitcoin.com · Refreshing cached headlines";
    } else {
      feedStatus.textContent = lastFeedKey
        ? "Bitcoin.com · Showing previous headlines — retrying in 5 minutes"
        : "Bitcoin news temporarily unavailable — retrying in 5 minutes";
    }
  }

  function clearStreamTimers() {
    clearTimeout(connectTimer);
    connectTimer = null;
    clearTimeout(watchdogTimer);
    watchdogTimer = null;
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }

  function failStream(es, owner) {
    es.close();
    if (stream === es) stream = null;
    clearStreamTimers();
    if (!running || document.hidden || owner !== generation) return;
    priceError = "Price stream interrupted; retained quotes may be out of date. Retrying automatically.";
    if (!lastFeedKey) {
      feedStatus.textContent = "Bitcoin news temporarily unavailable — retrying shortly";
    }
    render();
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      connectStream();
    }, retryJitterMs());
  }

  function connectStream() {
    if (!running || document.hidden) return;
    clearStreamTimers();
    if (stream) {
      stream.close();
      stream = null;
    }
    const owner = generation;
    const es = new EventSource("/api/events");
    stream = es;

    const armWatchdog = () => {
      clearTimeout(connectTimer);
      connectTimer = null;
      clearTimeout(watchdogTimer);
      watchdogTimer = setTimeout(() => {
        if (running && owner === generation && stream === es) failStream(es, owner);
      }, 35000);
    };

    connectTimer = setTimeout(() => {
      if (running && owner === generation && stream === es) failStream(es, owner);
    }, 8000);

    es.addEventListener("open", () => {
      if (!running || document.hidden || owner !== generation || stream !== es) {
        es.close();
        return;
      }
      armWatchdog();
    });
    es.addEventListener("ping", () => {
      if (!running || document.hidden || owner !== generation || stream !== es) return;
      armWatchdog();
    });
    es.addEventListener("viewers", event => {
      if (!running || document.hidden || owner !== generation || stream !== es) return;
      const count = Number(event.data);
      if (!Number.isSafeInteger(count) || count < 0 || !event.data.trim()) return;
      armWatchdog();
      if (lastData) lastData.active_viewers = count;
      el.viewers.textContent = String(count);
    });
    es.addEventListener("price", event => {
      if (!running || document.hidden || owner !== generation || stream !== es) return;
      armWatchdog();
      try {
        applyPrice(JSON.parse(event.data), performance.now());
        render();
      } catch {
        failStream(es, owner);
      }
    });
    es.addEventListener("news", event => {
      if (!running || document.hidden || owner !== generation || stream !== es) return;
      armWatchdog();
      try {
        applyNewsObject(JSON.parse(event.data));
      } catch {
        applyNewsObject(null);
      }
    });
    es.addEventListener("error", () => {
      if (stream !== es) return;
      failStream(es, owner);
    });
  }

  async function pollFallbackPrice() {
    const worker = fallback.price;
    if (!running || document.hidden || worker.busy) return;
    clearTimeout(worker.timer);
    worker.timer = null;
    worker.busy = true;
    const owner = generation;
    const requestedAt = performance.now();
    const controller = new AbortController();
    worker.controller = controller;
    const deadline = setTimeout(() => controller.abort(), 8000);
    let failed = false;
    try {
      const response = await fetch("/api/price", { signal: controller.signal, cache: "no-store" });
      if (!response.ok && response.status !== 503) throw new Error("Price request rejected");
      const data = validate(await response.json());
      if (response.status === 503 && data.status !== "UNAVAILABLE") throw new Error("Invalid unavailable response");
      if (running && !document.hidden && owner === generation) applyPrice(data, requestedAt);
    } catch {
      failed = true;
      if (running && !document.hidden && owner === generation) {
        priceError = "Price update unavailable; retained quotes may be out of date. Retrying automatically.";
      }
    } finally {
      controller.abort();
      clearTimeout(deadline);
      worker.controller = null;
      worker.busy = false;
      if (running && !document.hidden) {
        render();
        worker.timer = setTimeout(pollFallbackPrice, owner !== generation ? 0 : failed ? retryJitterMs() : 5000);
      }
    }
  }

  async function pollFallbackNews() {
    const worker = fallback.news;
    if (!running || document.hidden || worker.busy) return;
    if (performance.now() < worker.nextCheck) {
      clearTimeout(worker.timer);
      worker.timer = setTimeout(pollFallbackNews, Math.max(0, worker.nextCheck - performance.now()));
      return;
    }
    clearTimeout(worker.timer);
    worker.timer = null;
    worker.busy = true;
    const owner = generation;
    const controller = new AbortController();
    worker.controller = controller;
    const deadline = setTimeout(() => controller.abort(), 15000);
    let retryDelay = 300000;
    try {
      const response = await fetch("/api/news", { signal: controller.signal });
      const retryAfter = Number(response.headers.get("Retry-After"));
      if ((response.status === 429 || response.status === 503 || response.ok)
          && Number.isFinite(retryAfter) && retryAfter > 0) {
        retryDelay = Math.min(30, Math.max(1, retryAfter)) * 1000;
      }
      if (!response.ok) throw new Error("RSS unavailable");
      const data = await response.json();
      if (running && !document.hidden && owner === generation) {
        if (data.refreshing) retryDelay = 2000;
        if (!renderFeedItems(data.items)) throw new Error("No headlines");
        applyFeedStatus(data);
      }
    } catch {
      if (running && !document.hidden && owner === generation) {
        const retry = retryDelay < 300000 ? "retrying shortly" : "retrying in 5 minutes";
        feedStatus.textContent = lastFeedKey
          ? `Bitcoin.com · Showing previous headlines — ${retry}`
          : `Bitcoin news temporarily unavailable — ${retry}`;
      }
    } finally {
      controller.abort();
      clearTimeout(deadline);
      worker.controller = null;
      worker.busy = false;
      if (running && !document.hidden && owner === generation) {
        worker.nextCheck = performance.now() + retryDelay;
      }
      if (running && !document.hidden && !worker.busy) {
        worker.timer = setTimeout(pollFallbackNews, Math.max(0, worker.nextCheck - performance.now()));
      }
    }
  }

  function start() {
    document.documentElement.classList.toggle("page-hidden", document.hidden);
    if (running || document.hidden) return;
    running = true;
    generation++;
    render();
    if (hasSse) {
      connectStream();
    } else {
      pollFallbackPrice();
      pollFallbackNews();
    }
    ageTimer = setInterval(render, 1000);
  }

  function stop() {
    document.documentElement.classList.add("page-hidden");
    if (!running) return;
    running = false;
    feedBottomSince = null;
    generation++;
    clearInterval(ageTimer);
    ageTimer = null;
    clearStreamTimers();
    if (stream) {
      stream.close();
      stream = null;
    }
    for (const worker of Object.values(fallback)) {
      clearTimeout(worker.timer);
      worker.timer = null;
      worker.controller?.abort();
    }
    status("IDLE");
    el.note.textContent = "Tracking paused while this page is hidden. Quotes will be checked when you return.";
  }

  updateFeedToggle();
  feedToggle.addEventListener("click", () => { feedPaused = !feedPaused; feedBottomSince = null; updateFeedToggle(); });
  reducedMotion.addEventListener("change", () => { feedPaused = reducedMotion.matches; feedBottomSince = null; updateFeedToggle(); });
  feedWindow.addEventListener("mouseenter", () => { feedHovered = true; feedBottomSince = null; });
  feedWindow.addEventListener("mouseleave", () => { feedHovered = false; });
  feedWindow.addEventListener("focusin", () => { feedBottomSince = null; });
  for (const event of ["wheel", "touchstart", "pointerdown", "keydown"]) {
    feedWindow.addEventListener(event, () => { feedPaused = true; feedBottomSince = null; updateFeedToggle(); }, { passive: true });
  }
  setInterval(() => {
    if (!running || feedPaused || feedHovered || document.hidden || feedWindow.matches(":focus-within")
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

  try {
    const bootEl = document.getElementById("initial-state");
    if (bootEl?.textContent) {
      const boot = JSON.parse(bootEl.textContent);
      if (boot?.price) {
        try { applyPrice(boot.price, performance.now()); } catch { /* Wait for live stream. */ }
      }
      if (boot?.news?.items && renderFeedItems(boot.news.items)) {
        applyFeedStatus(boot.news);
        if (!boot.news.stale && !boot.news.refreshing) {
          fallback.news.nextCheck = performance.now() + 300000;
        }
      }
    }
  } catch { /* Ignore malformed SSR state. */ }

  if (!hasSse && !hasFetchFallback) {
    status("UNSUPPORTED");
    el.avg.textContent = "Unavailable";
    el.note.textContent = "This browser cannot safely stream or fetch live updates. Use a browser with EventSource or fetch + AbortController support.";
    return;
  }

  document.addEventListener("visibilitychange", () => document.hidden ? stop() : start());
  window.addEventListener("pagehide", stop);
  window.addEventListener("pageshow", start);
  if (document.hidden) {
    document.documentElement.classList.add("page-hidden");
    status("IDLE");
    el.note.textContent = "Open this tab to start price tracking.";
  } else {
    start();
  }
})();
