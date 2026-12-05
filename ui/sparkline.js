// Requests per minute over the last 30 minutes, as a bar graph in each running tunnel.
// Bars rise from the line, and failed requests hang below it.
// app.js calls window.cfSparkline.render(t, card) whenever it renders a card. The counts come
// from cloudflared's metrics (t.requests, t.requestErrors), which only ever go up during a run.
(() => {
  "use strict";

  const MINUTES = 30;
  // The SVG stretches to the width it gets.
  const W = 360;
  const H = 52;
  const BASE = 38;
  const BAR = 7;
  const MINUTE = 60_000;

  /** id -> { status, req, err, buckets: Map(minute -> {req, err}), recent: [{at, req, err}] } */
  const runs = new Map();

  const minuteOf = (ms) => Math.floor(ms / MINUTE);

  function prune(run, now) {
    const oldest = minuteOf(now) - MINUTES + 1;
    for (const m of run.buckets.keys()) if (m < oldest) run.buckets.delete(m);
    run.recent = run.recent.filter((r) => r.at > now - MINUTE);
  }

  function record(t) {
    const now = Date.now();
    const req = t.requests ?? 0;
    const err = t.requestErrors ?? 0;
    let run = runs.get(t.id);
    if (!run) {
      // Requests from before the window first saw this tunnel have no times, so they only
      // set the starting point.
      runs.set(t.id, { status: t.status, req, err, buckets: new Map(), recent: [] });
      return;
    }
    if (t.status === "starting" && run.status !== "starting") {
      // A new run counts from zero and starts a new graph.
      Object.assign(run, { req: 0, err: 0, buckets: new Map(), recent: [] });
    }
    run.status = t.status;
    let dReq = req - run.req;
    let dErr = err - run.err;
    if (dReq < 0 || dErr < 0) {
      // cloudflared restarted and its counters went back to zero.
      dReq = req;
      dErr = err;
    }
    run.req = req;
    run.err = err;
    if (dReq > 0 || dErr > 0) {
      const m = minuteOf(now);
      const b = run.buckets.get(m) ?? { req: 0, err: 0 };
      b.req += dReq;
      b.err += dErr;
      run.buckets.set(m, b);
      run.recent.push({ at: now, req: dReq, err: dErr });
    }
    prune(run, now);
  }

  const plural = (n, word) => `${n.toLocaleString()} ${word}${n === 1 ? "" : "s"}`;

  function draw(id, card, show) {
    const box = card.querySelector(".card-spark");
    const run = runs.get(id);
    box.hidden = !show || !run;
    if (box.hidden) return;

    const now = Date.now();
    prune(run, now);
    const last = minuteOf(now);
    const values = [];
    for (let m = last - MINUTES + 1; m <= last; m++) values.push(run.buckets.get(m) ?? { req: 0, err: 0 });
    const peak = Math.max(0, ...values.map((v) => v.req));
    const step = W / MINUTES;
    const rect = (cls, i, y, h) =>
      `<rect class="${cls}" x="${(i * step + (step - BAR) / 2).toFixed(1)}" y="${y.toFixed(1)}" width="${BAR}" height="${h.toFixed(1)}"/>`;
    const bars = values
      .map((v, i) => {
        const h = v.req ? Math.max(2, (v.req / Math.max(4, peak)) * (BASE - 2)) : 0;
        const down = v.err ? Math.min(H - BASE - 2, 3 + v.err * 2) : 0;
        return (h ? rect("spark-ok", i, BASE - h, h) : "") + (down ? rect("spark-err", i, BASE + 2, down) : "");
      })
      .join("");

    const rate = run.recent.reduce((n, r) => n + r.req, 0);
    const failed = run.recent.reduce((n, r) => n + r.err, 0);
    const failedTotal = values.reduce((n, v) => n + v.err, 0);
    let tip = `Requests per minute over the last ${MINUTES} minutes. Last minute: ${plural(rate, "request")}`;
    tip += failed ? `, ${failed.toLocaleString()} failed.` : ".";
    if (peak) tip += ` Busiest minute: ${peak.toLocaleString()}.`;
    if (failedTotal) tip += ` Red bars below the line are failed requests.`;
    box.title = tip;
    box.setAttribute("aria-label", tip);
    box.innerHTML =
      `<svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="none" aria-hidden="true">` +
      `<line class="spark-base" x1="0" y1="${BASE + 0.5}" x2="${W}" y2="${BASE + 0.5}"/>${bars}</svg>` +
      `<span class="spark-axis"><span>${MINUTES} min ago</span><span>Requests per minute</span><span>Now</span></span>`;
  }

  function render(t, card) {
    record(t);
    draw(t.id, card, t.status === "running");
  }

  // Minutes pass without new events, so move the graphs along.
  setInterval(() => {
    for (const [id, run] of runs) {
      const card = document.querySelector(`.card[data-id="${CSS.escape(id)}"]`);
      if (!card) runs.delete(id);
      else if (run.status === "running") draw(id, card, true);
    }
  }, 5000);

  window.cfSparkline = { render };
})();
