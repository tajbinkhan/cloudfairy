"use strict";

// Keyboard shortcuts. Uses tunnels, toast and $ from app.js, and drives the open tunnel by clicking
// their buttons, so every shortcut goes through the same code as the mouse.
(() => {
  const isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
  const MOD = isMac ? "Cmd" : "Ctrl";
  const modPressed = (e) => (isMac ? e.metaKey : e.ctrlKey);

  const SHORTCUTS = [
    [[MOD, "N"], "Add a tunnel"],
    [["Tab"], "Move to the next button or field"],
    [["↑", "↓"], "Move between tunnels"],
    [["Space"], "Start or stop the tunnel"],
    [[MOD, "C"], "Copy its public link"],
    [["O"], "Open its link in your browser"],
    [["L"], "Show its logs"],
    [["R"], "Show its requests"],
    [["?"], "Show these shortcuts"],
    [["Esc"], "Close a dialog, menu or request"],
  ];

  function buildHelp() {
    const dialog = document.createElement("dialog");
    dialog.id = "shortcuts-dialog";
    dialog.className = "dialog";
    // Modifier combinations read "Ctrl + N", alternatives read "↑ ↓".
    const kbd = (keys) => keys.map((k) => `<kbd>${escapeHtml(k)}</kbd>`).join(keys[0] === MOD ? " + " : " ");
    dialog.innerHTML = `
      <form method="dialog">
        <h2>Keyboard shortcuts</h2>
        <p class="hint">These keys work on the tunnel that is open. The arrow keys and Space need the tunnel list focused.</p>
        <dl class="shortcut-list">
          ${SHORTCUTS.map(([keys, what]) => `<dt>${kbd(keys)}</dt><dd>${escapeHtml(what)}</dd>`).join("")}
        </dl>
        <div class="dialog-actions">
          <button class="btn primary" value="close" type="submit">Done</button>
        </div>
      </form>`;
    document.body.append(dialog);
    return dialog;
  }

  let help = null;
  function openHelp() {
    help ??= buildHelp();
    help.showModal();
  }

  function focusComposer() {
    sidePanel.select(null, { focus: true });
    $("#target").select();
  }

  function isTyping(el) {
    return !!el && (el.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(el.tagName));
  }

  function press(card, selector) {
    $(selector, card)?.click();
  }

  function withLink(card, selector) {
    const t = tunnels.get(card.dataset.id);
    if (!t?.publicUrl) {
      toast("Start the tunnel to get a link");
      return;
    }
    press(card, selector);
  }

  document.addEventListener("keydown", (e) => {
    if (e.defaultPrevented || e.isComposing) return;
    const mod = modPressed(e) && !e.altKey;
    const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    // Keep the webview from opening a new window, even when the shortcut can't run.
    if (mod && !e.shiftKey && key === "n") e.preventDefault();
    if (document.querySelector("dialog[open]") || isTyping(e.target)) return;

    if (mod && !e.shiftKey && key === "n") {
      focusComposer();
      return;
    }
    if (e.key === "?" && !modPressed(e) && !e.altKey) {
      e.preventDefault();
      openHelp();
      return;
    }

    const card = sidePanel.selected() && cardFor(sidePanel.selected());
    if (!card) return;
    const inList = Boolean(e.target.closest?.(".side-item"));
    if (mod && !e.shiftKey && key === "c") {
      // Selected text copies as usual.
      if (window.getSelection()?.toString()) return;
      e.preventDefault();
      withLink(card, '.url-actions [data-action="copy"]');
      return;
    }
    if (modPressed(e) || e.altKey || e.shiftKey) return;
    switch (key) {
      case "Escape": {
        const menu = $(".menu[open]", card);
        if (menu) {
          menu.open = false;
          $("summary", menu).focus();
        } else {
          press(card, '.req-detail:not([hidden]) [data-action="close-request"]');
        }
        break;
      }
      case "ArrowDown":
      case "ArrowUp":
        if (!inList) return;
        e.preventDefault();
        sidePanel.move(key === "ArrowDown" ? 1 : -1);
        break;
      case " ":
        // On any other button, Space presses that button.
        if (!inList) return;
        e.preventDefault();
        press(card, '[data-action="toggle"]');
        break;
      case "o":
        e.preventDefault();
        withLink(card, '.url-actions [data-action="open"]');
        break;
      case "l":
        e.preventDefault();
        press(card, '[data-action="logs"]');
        break;
      case "r":
        e.preventDefault();
        press(card, '[data-action="requests"]');
        break;
    }
  });
})();
