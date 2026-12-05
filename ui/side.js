"use strict";

// The side panel: one row per tunnel, and which tunnel is open on the right.
// Loaded before app.js. It uses app.js's helpers only inside functions called later.
window.sidePanel = (() => {
  const list = document.getElementById("side-list");
  const newBtn = document.getElementById("new-tunnel");
  const newView = document.getElementById("new-view");

  /** id of the open tunnel, or null while the new tunnel form shows */
  let selected = null;
  /** "requests" or "logs". Stays the same when another tunnel is opened. */
  let tab = "requests";

  const items = () => [...list.children];
  const itemFor = (id) => items().find((el) => el.dataset.id === id);

  function portOf(t) {
    try {
      const u = new URL(t.target);
      return u.port || (u.protocol === "https:" ? "443" : "80");
    } catch {
      return "";
    }
  }

  function template(t) {
    const el = document.createElement("button");
    el.type = "button";
    el.className = "side-item";
    el.dataset.id = t.id;
    el.tabIndex = -1;
    el.innerHTML = `
      <span class="dot"></span><span class="side-name"></span><span class="side-port"></span>
      <span class="side-sub"><span class="long"></span><span class="short"></span></span><span class="side-time"></span>`;
    return el;
  }

  /** "47m" or "2h 14m". Seconds only show in the first minute, so the panel stays still. */
  function liveTime(t) {
    const up = formatUptime(t.startedAt);
    return up.includes("h") ? up : up.split(" ")[0];
  }

  const SHORT = { starting: "Starting", reconnecting: "Offline", restarting: "Retrying", error: "Failed", stopped: "Stopped" };

  /** Updates a tunnel's row. `card` already shows the tunnel's current status. */
  function render(t, card) {
    let el = itemFor(t.id);
    if (!el) {
      el = template(t);
      list.prepend(el);
      syncFocus();
    }
    const status = card.dataset.status;
    const live = status === "running";
    const text = $(".status-text", card).textContent;
    el.dataset.status = status;
    el.title = `${t.name}, ${t.kind === "folder" ? t.folder : t.target}`;
    $(".side-name", el).textContent = t.name;

    const port = $(".side-port", el);
    if (t.kind !== "folder") port.textContent = portOf(t);
    else if (!port.firstElementChild) port.innerHTML = ICON.folder;

    const requests = t.requests ?? 0;
    const failed = t.requestErrors ?? 0;
    const long = $(".side-sub .long", el);
    long.textContent = !live ? text : requests ? plural(requests, "request") : "No requests yet";
    if (live && failed) {
      const bad = document.createElement("span");
      bad.className = "failed";
      bad.textContent = `${failed.toLocaleString()} failed`;
      long.append(", ", bad);
    }
    $(".side-sub .short", el).textContent = live ? `${requests.toLocaleString()} req` : SHORT[status] ?? text;
    $(".side-time", el).textContent = live ? liveTime(t) : "";
  }

  /** One row is in the Tab order, and the arrow keys move from there. */
  function syncFocus() {
    const rows = items();
    const stop = itemFor(selected) ?? rows[0];
    for (const el of rows) {
      el.tabIndex = el === stop ? 0 : -1;
      el.setAttribute("aria-current", String(el.dataset.id === selected));
    }
    newBtn.setAttribute("aria-current", String(selected === null));
  }

  /** Opens a tunnel, or the new tunnel form when `id` is null. */
  function select(id, { focus = false } = {}) {
    if (id !== selected) {
      const old = selected && cardFor(selected);
      if (old) {
        closeLogs(selected, old);
        closeRequests(selected, old);
        $(".menu", old).open = false;
        old.hidden = true;
      }
      selected = id;
    }
    const card = id && cardFor(id);
    newView.hidden = Boolean(card);
    if (card) {
      card.hidden = false;
      showTab(id, card, tab);
    }
    syncFocus();
    if (focus) {
      const el = card ? itemFor(id) : document.getElementById("target");
      el?.focus();
      el?.scrollIntoView({ block: "nearest" });
    }
  }

  /** Switches the open tunnel's tab. */
  function openTab(name) {
    tab = name;
    const card = selected && cardFor(selected);
    if (card) showTab(selected, card, tab);
  }

  /** Drops rows of removed tunnels. When the open one is gone, its neighbour opens. */
  function sync() {
    const rows = items();
    const gone = rows.filter((el) => !tunnels.has(el.dataset.id));
    if (!gone.length) return;
    let next = selected;
    if (selected && !tunnels.has(selected)) {
      const at = rows.findIndex((el) => el.dataset.id === selected);
      const alive = (el) => tunnels.has(el.dataset.id);
      next = (rows.slice(at + 1).find(alive) ?? rows.slice(0, at).reverse().find(alive))?.dataset.id ?? null;
    }
    for (const el of gone) el.remove();
    if (next !== selected) select(next, { focus: true });
    else syncFocus();
  }

  /** Opens the tunnel `step` rows away. */
  function move(step) {
    const rows = items();
    const next = rows[rows.findIndex((el) => el.dataset.id === selected) + step];
    if (next) select(next.dataset.id, { focus: true });
  }

  list.addEventListener("click", (ev) => {
    const el = ev.target.closest(".side-item");
    if (el) select(el.dataset.id);
  });
  newBtn.addEventListener("click", () => select(null, { focus: true }));
  // The menu in the open tunnel closes when something else is clicked.
  document.addEventListener("click", (ev) => {
    for (const menu of document.querySelectorAll(".menu[open]")) if (!menu.contains(ev.target)) menu.open = false;
  });

  return { render, select, openTab, sync, move, liveTime, selected: () => selected };
})();
