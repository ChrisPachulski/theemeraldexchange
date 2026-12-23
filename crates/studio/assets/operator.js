// Platform operator: create and suspend tenants, see billable usage.
// The operator token is kept in memory only (not in storage, not a cookie).
"use strict";
(() => {
  const { el, clear, api, bytes, errorText } = window.Studio;
  const main = document.getElementById("main");
  let token = "";
  const call = (method, path, body) => api(method, path, body, { Authorization: `Bearer ${token}` });

  function signIn(message) {
    clear(main);
    const input = el("input", { type: "password", required: true, autocomplete: "off" });
    main.append(el("h1", { text: "Operator" }),
      el("form", { class: "stack", onsubmit: (e) => { e.preventDefault(); token = input.value; render(); } },
        el("label", {}, "Operator token", input), el("button", { type: "submit", text: "Continue" }),
        el("p", { class: "error", text: message || "" })));
  }

  async function render() {
    const r = await call("GET", "/api/platform/tenants");
    if (!r.ok) { signIn(r.status === 401 ? "That token was not accepted." : errorText(r)); return; }
    clear(main);
    const base = r.data.base_domain;
    const port = location.port ? `:${location.port}` : "";
    const msg = el("p", {});
    const slug = el("input", { type: "text", required: true, placeholder: "slug (web address)" });
    const name = el("input", { type: "text", required: true, placeholder: "Business name" });
    const owner = el("input", { type: "email", required: true, placeholder: "Owner email" });
    main.append(el("h1", { text: "Tenants" }),
      el("table", {}, el("thead", {}, el("tr", {}, ["Business", "Address", "Storage", "Minutes watched", "Bandwidth", "State", ""].map((h) => el("th", { text: h })))),
        el("tbody", {}, (r.data.tenants || []).map((t) => {
          const host = `${t.slug}.${base}${port}`;
          return el("tr", {},
            el("td", { text: t.display_name }),
            el("td", {}, el("a", { href: `${location.protocol}//${host}/`, text: host }), t.custom_domain ? el("div", { class: "muted", text: t.custom_domain }) : null),
            el("td", { text: bytes(t.usage.storage_bytes) }),
            el("td", { text: String(Math.floor(t.usage.watched_seconds / 60)) }),
            el("td", { text: bytes(t.usage.bandwidth_bytes) }),
            el("td", { text: t.suspended ? "suspended" : "active" }),
            el("td", {}, el("button", { class: "small secondary", text: t.suspended ? "Resume" : "Suspend", onclick: async () => {
              await call("PATCH", `/api/platform/tenants/${encodeURIComponent(t.id)}`, { suspended: !t.suspended });
              render();
            } }), " ", el("button", { class: "small secondary", text: "Move from Vimeo", onclick: () => {
              clear(main);
              const panel = el("div", {});
              main.append(el("h1", { text: t.display_name }), el("p", {}, el("button", { class: "small secondary", text: "All tenants", onclick: render })), panel);
              window.Studio.movePanel(panel, call, `/api/platform/tenants/${encodeURIComponent(t.id)}`);
            } })));
        }))),
      el("h2", { text: "New tenant" }),
      el("form", { class: "stack", onsubmit: async (e) => {
        e.preventDefault();
        const c = await call("POST", "/api/platform/tenants", { slug: slug.value, display_name: name.value, owner_email: owner.value });
        if (!c.ok) { msg.textContent = errorText(c); return; }
        await render();
        main.append(el("p", {}, "Owner's one-time link: ", el("code", { text: `${location.protocol}//${c.data.host}${port}${c.data.owner_claim_path}` })));
      } }, slug, name, owner, el("button", { type: "submit", text: "Create tenant" }), msg));
  }

  signIn("");
})();
