"use strict";

// Splits the Edit and Settings dialogs into sections with a list of them on the left.
// Loaded last, because lifecycle, transfer and proxy add their own fields to these dialogs.
(() => {
  // Whatever isn't listed stays outside the sections: the title, errors and buttons.
  const DIALOGS = {
    "edit-dialog": {
      Basics: [field("edit-name"), field("edit-target"), byId("edit-folder-row"), document.querySelector(".link-kind")],
      Access: [document.querySelector(".proxy-options"), check("edit-rewrite-host"), byId("edit-rewrite-hint")],
      "While it runs": [check("edit-start-on-open"), group("edit-restart")],
      "New link": [group("edit-url-file")],
    },
    "settings-dialog": {
      cloudflared: [byId("cf-detail").closest(".cf-box"), field("cf-custom"), field("protocol"), document.querySelector("#settings-form > .hint")],
      Accounts: [byId("cf-account"), byId("ts-box")],
      Requests: [group("route-through-proxy")],
      Background: [group("close-to-tray")],
      "Saved tunnels": [group("export-tunnels")],
    },
  };

  function byId(id) {
    return document.getElementById(id);
  }
  function field(id) {
    return byId(id).closest(".field");
  }
  function check(id) {
    return byId(id).closest(".check");
  }
  function group(id) {
    return byId(id).closest(".field-group");
  }

  function build(dialog, sections) {
    const nav = document.createElement("nav");
    nav.setAttribute("aria-label", "Sections");
    const body = document.createElement("div");
    body.className = "section-body";
    const buttons = [];

    const show = (index) => {
      buttons.forEach((b, i) => b.setAttribute("aria-current", String(i === index)));
      [...body.children].forEach((s, i) => (s.hidden = i !== index));
      body.scrollTop = 0;
    };

    for (const [title, parts] of Object.entries(sections)) {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = title;
      const index = buttons.push(button) - 1;
      button.addEventListener("click", () => show(index));
      nav.append(button);
      const section = document.createElement("section");
      section.setAttribute("aria-label", title);
      section.append(...parts);
      body.append(section);
    }
    // The Edit form saves on Enter; on these buttons Enter should open the section instead.
    nav.addEventListener("keydown", (e) => {
      if (e.key === "Enter") e.stopPropagation();
    });

    const wrap = document.createElement("div");
    wrap.className = "sections";
    wrap.append(nav, body);
    dialog.querySelector("h2").after(wrap);
    dialog.classList.add("sectioned");
    dialog.addEventListener("close", () => show(0));
    show(0);
  }

  for (const [id, sections] of Object.entries(DIALOGS)) build(byId(id), sections);
})();
