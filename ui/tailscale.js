"use strict";

// Tailscale tunnels in the window: the "Share through" choice for new tunnels, the Tailscale box
// in Settings, and the words cards use. The Edit dialog's link choice is in named.js.
// Loaded before app.js; it uses app.js's helpers only inside functions called later.
window.tailscaleUi = (() => {
  const { invoke } = window.__TAURI__.core;
  const byId = (id) => document.getElementById(id);

  /** {installed, connected, version, dnsName, problem} from the tailscale_info command */
  let info = { installed: false };

  const uses = (t) => t?.provider === "funnel" || t?.provider === "tailnet";

  /** The service that carries a tunnel's traffic. */
  const service = (t) => (uses(t) ? "Tailscale" : "Cloudflare");

  function cardTags(t) {
    if (t.provider === "funnel") return ["Tailscale Funnel"];
    if (t.provider === "tailnet") return ["Tailnet only"];
    return [];
  }

  /** The text where a card's link goes before there is one. */
  function placeholder(t) {
    const kind = t.provider === "tailnet" ? "tailnet link" : "public URL";
    return t.status === "starting" ? `Asking ${service(t)} for a ${kind}…` : `Start the tunnel to get a ${kind}.`;
  }

  // ---------------------------------------------------------------- new tunnels

  const provider = () => (byId("provider-field").hidden ? "cloudflare" : byId("provider").value);

  /** A hostname on a Cloudflare domain only makes sense for a Cloudflare tunnel. */
  function renderComposer() {
    byId("provider-field").hidden = !info.installed;
    byId("domain-field").hidden = !account.signedIn || provider() !== "cloudflare";
  }

  /** Applies the choice to a tunnel that was just added, before its first start. */
  async function applyTo(view) {
    const choice = provider();
    return choice === "cloudflare" ? view : invoke("set_tunnel_provider", { id: view.id, provider: choice });
  }

  // ---------------------------------------------------------------- settings

  function renderSettings() {
    const version = info.version ? `Version ${info.version}` : "Installed";
    byId("ts-detail").textContent = info.connected ? `${version} · connected` : info.problem ?? "Checking…";
    byId("ts-name").textContent = info.connected ? info.dnsName ?? "" : "";
    byId("ts-download").hidden = info.installed || !info.problem;
  }

  async function refresh() {
    try {
      info = await invoke("tailscale_info");
    } catch (e) {
      info = { installed: false, problem: errText(e) };
    }
    renderSettings();
    renderComposer();
  }

  function init() {
    byId("provider").addEventListener("change", renderComposer);
    byId("ts-download").addEventListener("click", () => {
      invoke("open_url", { url: "https://tailscale.com/download" }).catch((e) => toast(errText(e)));
    });
    refresh();
  }

  return { uses, service, cardTags, placeholder, renderComposer, applyTo, refresh, init, installed: () => info.installed };
})();
