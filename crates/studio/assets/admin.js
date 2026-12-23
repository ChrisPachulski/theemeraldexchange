// Tenant admin: videos (upload, publish), look, members, usage.
"use strict";
(() => {
  const { state, el, clear, api, loadSession, loadBranding, duration, bytes, date, errorText } = window.Studio;
  const main = document.getElementById("main");
  let tab = "videos";
  let timer = null;

  function tabs() {
    const names = [["videos", "Videos"], ["look", "Look"], ["members", "Members"], ["usage", "Usage"]];
    return el("div", { class: "tabs" }, names.map(([id, label]) =>
      el("button", { class: tab === id ? "on" : "", text: label, onclick: () => { tab = id; render(); } })));
  }

  async function videosTab(root) {
    const msg = el("p", { class: "error" });
    const title = el("input", { type: "text", required: true, placeholder: "Title" });
    const desc = el("textarea", { rows: 2, placeholder: "Description" });
    const tagsIn = el("input", { type: "text", placeholder: "Tags, comma separated" });
    const free = el("input", { type: "checkbox" });
    const file = el("input", { type: "file", accept: "video/*,.mkv,.mp4,.mov,.ts" });
    root.append(el("h2", { text: "Add a video" }),
      el("form", { class: "stack", onsubmit: async (e) => {
        e.preventDefault();
        msg.textContent = "";
        const r = await api("POST", "/api/admin/videos", {
          title: title.value, description: desc.value, free: free.checked,
          tags: tagsIn.value.split(",").map((t) => t.trim()).filter(Boolean),
        });
        if (!r.ok) { msg.textContent = errorText(r); return; }
        if (file.files[0]) {
          msg.textContent = "Uploading...";
          const u = await api("PUT", `/api/admin/videos/${encodeURIComponent(r.data.id)}/source`, file.files[0]);
          msg.textContent = u.ok ? "" : errorText(u);
        }
        render();
      } },
        el("label", {}, "Title", title), el("label", {}, "Description", desc), el("label", {}, "Tags", tagsIn),
        el("label", { class: "row" }, free, " Free to watch (otherwise members only)"),
        el("label", {}, "Video file", file),
        el("button", { type: "submit", text: "Create and upload" }), msg));

    const r = await api("GET", "/api/admin/videos");
    const rows = (r.data.videos || []).map((v) => {
      const upload = el("input", { type: "file", accept: "video/*,.mkv,.mp4,.mov,.ts" });
      const patch = async (body) => { await api("PATCH", `/api/admin/videos/${encodeURIComponent(v.id)}`, body); render(); };
      return el("tr", {},
        el("td", {}, el("strong", { text: v.title }), el("div", { class: "muted", text: (v.tags || []).join(", ") })),
        el("td", { text: `${v.media_status}${v.renditions ? ` (${v.renditions})` : ""}` }),
        el("td", { text: v.duration_secs ? duration(v.duration_secs) : "" }),
        el("td", { text: bytes(v.storage_bytes) }),
        el("td", {}, el("div", { class: "row" },
          el("button", { class: "small", text: v.state === "published" ? "Unpublish" : "Publish", onclick: () => patch({ state: v.state === "published" ? "draft" : "published" }) }),
          el("button", { class: "small secondary", text: v.access === "free" ? "Make members-only" : "Make free", onclick: () => patch({ access: v.access === "free" ? "paid" : "free" }) }),
          upload,
          el("button", { class: "small secondary", text: "Upload file", onclick: async () => {
            if (!upload.files[0]) return;
            await api("PUT", `/api/admin/videos/${encodeURIComponent(v.id)}/source`, upload.files[0]);
            render();
          } }),
          el("button", { class: "small secondary", text: "Delete", onclick: async () => {
            if (!window.confirm("Delete this video and its files?")) return;
            await api("DELETE", `/api/admin/videos/${encodeURIComponent(v.id)}`);
            render();
          } }))),
        el("td", { text: v.state === "published" ? (v.publish_at && v.publish_at * 1000 > Date.now() ? `scheduled ${date(v.publish_at)}` : "published") : "draft" }));
    });
    root.append(el("h2", { text: "Videos" }),
      el("table", {}, el("thead", {}, el("tr", {}, ["Title", "Conversion", "Length", "Storage", "Actions", "State"].map((h) => el("th", { text: h })))), el("tbody", {}, rows)));
    const busy = (r.data.videos || []).some((v) => v.media_status === "queued" || v.media_status === "processing");
    if (busy) timer = setTimeout(render, 3000);
  }

  async function lookTab(root) {
    const b = (await api("GET", "/api/admin/branding")).data;
    const msg = el("p", { class: "error" });
    const f = {
      display_name: el("input", { type: "text", value: b.display_name || "" }),
      tagline: el("input", { type: "text", value: b.tagline || "" }),
      color_primary: el("input", { type: "color", value: b.color_primary }),
      color_accent: el("input", { type: "color", value: b.color_accent }),
      color_bg: el("input", { type: "color", value: b.color_bg }),
      color_text: el("input", { type: "color", value: b.color_text }),
      font: el("select", {}, (b.fonts || []).map((k) => el("option", { value: k, text: k }))),
      catalogue_visibility: el("select", {}, el("option", { value: "members", text: "Members only" }), el("option", { value: "public", text: "Anyone can browse" })),
      signup_mode: el("select", {}, el("option", { value: "open", text: "Anyone can sign up" }), el("option", { value: "invite", text: "Invite only" })),
      terms_url: el("input", { type: "url", value: b.terms_url || "", placeholder: "https://" }),
      privacy_url: el("input", { type: "url", value: b.privacy_url || "", placeholder: "https://" }),
      support_email: el("input", { type: "email", value: b.support_email || "" }),
    };
    f.font.value = b.font;
    f.catalogue_visibility.value = b.catalogue_visibility;
    f.signup_mode.value = b.signup_mode;
    const labels = { display_name: "Name", tagline: "Tagline", color_primary: "Main colour", color_accent: "Accent colour", color_bg: "Background", color_text: "Text", font: "Font", catalogue_visibility: "Catalogue", signup_mode: "Sign-up", terms_url: "Terms link", privacy_url: "Privacy link", support_email: "Support email" };
    const logo = el("input", { type: "file", accept: "image/png,image/jpeg,image/webp" });
    root.append(el("h2", { text: "Look" }),
      el("form", { class: "stack", onsubmit: async (e) => {
        e.preventDefault();
        const body = {};
        for (const [k, input] of Object.entries(f)) body[k] = input.value;
        const r = await api("PUT", "/api/admin/branding", body);
        if (r.ok && logo.files[0]) await api("PUT", "/api/admin/branding/logo", logo.files[0]);
        msg.textContent = r.ok ? "Saved. Reload to see it." : errorText(r);
      } },
        Object.entries(f).map(([k, input]) => el("label", {}, labels[k], input)),
        el("label", {}, "Logo (PNG, JPEG or WebP, up to 512 KB)", logo),
        el("p", { class: "muted", text: b.custom_domain ? "" : "Your own domain is set up by the platform operator." }),
        el("button", { type: "submit", text: "Save" }), msg));
  }

  async function membersTab(root) {
    const [m, p] = await Promise.all([api("GET", "/api/admin/members"), api("GET", "/api/admin/plans")]);
    const plans = p.data.plans || [];
    const msg = el("p", {});
    const email = el("input", { type: "email", required: true, placeholder: "Email" });
    root.append(el("h2", { text: "Invite a member" }),
      el("form", { class: "row", onsubmit: async (e) => {
        e.preventDefault();
        const r = await api("POST", "/api/admin/members", { email: email.value });
        clear(msg);
        if (r.ok) msg.append("Send them this one-time link: ", el("code", { text: location.origin + r.data.claim_path }));
        else msg.textContent = errorText(r);
      } }, email, el("button", { type: "submit", text: "Create" })), msg);
    const rows = (m.data.members || []).map((u) => el("tr", {},
      el("td", { text: u.email }), el("td", { text: u.role }),
      el("td", { text: u.active ? (u.has_password ? "active" : "not yet claimed") : "disabled" }),
      el("td", { text: u.subscribed ? "subscribed" : "" }),
      el("td", {}, u.role === "member" ? el("div", { class: "row" },
        plans.length ? el("button", { class: "small", text: "Give 30 days", onclick: async () => {
          await api("PUT", `/api/admin/members/${encodeURIComponent(u.id)}/subscription`, { plan_id: plans[0].id, status: "active", next_renewal_at: Math.floor(Date.now() / 1000) + 30 * 86400 });
          render();
        } }) : null,
        el("button", { class: "small secondary", text: u.active ? "Disable" : "Enable", onclick: async () => {
          await api("PATCH", `/api/admin/members/${encodeURIComponent(u.id)}`, { active: !u.active });
          render();
        } }),
        el("button", { class: "small secondary", text: "New password link", onclick: async () => {
          const r = await api("POST", `/api/admin/members/${encodeURIComponent(u.id)}/claim-link`, {});
          clear(msg);
          if (r.ok) msg.append("One-time link: ", el("code", { text: location.origin + r.data.claim_path }));
        } })) : null)));
    root.append(el("h2", { text: "Members" }),
      el("table", {}, el("thead", {}, el("tr", {}, ["Email", "Role", "Status", "Plan", "Actions"].map((h) => el("th", { text: h })))), el("tbody", {}, rows)));
  }

  async function usageTab(root) {
    const u = (await api("GET", "/api/admin/usage")).data;
    root.append(el("h2", { text: "Usage" }),
      el("table", {}, el("tbody", {},
        el("tr", {}, el("th", { text: "Storage" }), el("td", { text: bytes(u.storage_bytes) })),
        el("tr", {}, el("th", { text: "Minutes watched" }), el("td", { text: String(u.minutes_watched) })),
        el("tr", {}, el("th", { text: "Bandwidth" }), el("td", { text: bytes(u.bandwidth_bytes) })),
        el("tr", {}, el("th", { text: "Plays" }), el("td", { text: String(u.plays) })))),
      el("h2", { text: "By day" }),
      el("table", {}, el("thead", {}, el("tr", {}, ["Day", "Bandwidth", "Seconds watched", "Plays"].map((h) => el("th", { text: h })))),
        el("tbody", {}, (u.days || []).map((d) => el("tr", {}, el("td", { text: d.day }), el("td", { text: bytes(d.bandwidth_bytes) }), el("td", { text: String(d.watched_seconds) }), el("td", { text: String(d.plays) }))))));
  }

  async function render() {
    if (timer) { clearTimeout(timer); timer = null; }
    clear(main);
    if (!state.user || state.user.role === "member") {
      main.append(el("div", { class: "notice" }, "Sign in with an owner or staff account. ", el("a", { href: "/#/signin", text: "Sign in" })));
      return;
    }
    const root = el("div", {});
    main.append(el("h1", { text: "Admin" }), tabs(), root);
    if (tab === "videos") await videosTab(root);
    else if (tab === "look") await lookTab(root);
    else if (tab === "members") await membersTab(root);
    else await usageTab(root);
  }

  Promise.all([loadBranding(), loadSession()]).then(() => {
    document.getElementById("brand-name").textContent = state.branding ? state.branding.display_name : "";
    clear(document.getElementById("nav")).append(el("a", { href: "/", text: "View site" }));
    render();
  });
})();
