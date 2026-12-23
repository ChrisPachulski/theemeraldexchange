// The storefront: browse, sign up, sign in, watch, account.
"use strict";
(() => {
  const { state, el, clear, api, loadSession, loadBranding, safeLink, duration, date, errorText } = window.Studio;
  const main = document.getElementById("main");
  let player = null;
  let heartbeat = null;

  function stopPlayer() {
    if (heartbeat) { clearInterval(heartbeat); heartbeat = null; }
    if (player) { player.destroy(); player = null; }
  }

  function renderChrome() {
    const b = state.branding;
    const name = b ? b.display_name : "";
    document.title = name;
    document.getElementById("brand-name").textContent = name;
    const logo = document.getElementById("logo");
    if (b && b.has_logo) { logo.src = "/logo"; logo.hidden = false; }
    const nav = clear(document.getElementById("nav"));
    if (state.user) {
      if (state.user.role !== "member") nav.append(el("a", { href: "/admin", text: "Admin" }));
      nav.append(el("a", { href: "#/account", text: "Account" }));
    } else {
      nav.append(el("a", { href: "#/signin", text: "Sign in" }));
      if (!b || b.signup_mode === "open") nav.append(el("a", { href: "#/signup", text: "Sign up" }));
    }
    const footer = clear(document.getElementById("footer"));
    if (!b) return;
    footer.append(el("span", { text: name }));
    const terms = safeLink(b.terms_url);
    const privacy = safeLink(b.privacy_url);
    if (terms) footer.append(el("a", { href: terms, rel: "noopener noreferrer", text: "Terms" }));
    if (privacy) footer.append(el("a", { href: privacy, rel: "noopener noreferrer", text: "Privacy" }));
    if (b.support_email) footer.append(el("span", { text: `Help: ${b.support_email}` }));
  }

  function card(v) {
    const thumb = v.has_thumb
      ? el("img", { class: "thumb", src: `/media/thumb/${encodeURIComponent(v.id)}`, alt: "", loading: "lazy" })
      : el("div", { class: "thumb" });
    return el("a", { class: "card", href: `#/v/${encodeURIComponent(v.id)}` },
      thumb,
      el("div", { class: "body" },
        el("span", { class: "title", text: v.title }),
        el("span", { class: v.free ? "badge" : "badge paid", text: v.free ? "Free" : "Members" }),
        el("div", { class: "muted", text: duration(v.duration_secs) })));
  }

  async function home(query, tag) {
    const params = new URLSearchParams();
    if (query) params.set("q", query);
    if (tag) params.set("tag", tag);
    const r = await api("GET", `/api/catalogue?${params}`);
    clear(main);
    const b = state.branding || {};
    if (b.tagline) main.append(el("p", { class: "muted", text: b.tagline }));
    if (r.status === 401) {
      main.append(el("div", { class: "notice" }, "Sign in to see the catalogue. ",
        el("a", { href: "#/signin", text: "Sign in" }),
        b.signup_mode === "open" ? " or " : null, b.signup_mode === "open" ? el("a", { href: "#/signup", text: "create an account" }) : null, "."));
      return;
    }
    if (!r.ok) { main.append(el("p", { class: "error", text: errorText(r) })); return; }
    const videos = r.data.videos || [];
    const byId = new Map(videos.map((v) => [v.id, v]));
    if (query || tag) {
      main.append(el("h1", { text: tag ? `Tagged: ${tag}` : `Results for: ${query}` }));
    } else {
      for (const c of r.data.collections || []) {
        const items = c.video_ids.map((id) => byId.get(id)).filter(Boolean);
        if (!items.length) continue;
        main.append(el("h2", { text: c.kind === "series" ? `${c.title} (series)` : c.title }));
        if (c.description) main.append(el("p", { class: "muted", text: c.description }));
        main.append(el("div", { class: "grid" }, items.map(card)));
      }
      main.append(el("h2", { text: "All titles" }));
    }
    if (!videos.length) main.append(el("p", { class: "muted", text: "Nothing here yet." }));
    main.append(el("div", { class: "grid" }, videos.map(card)));
    const plans = r.data.plans || [];
    if (plans.length && !query && !tag) {
      main.append(el("h2", { text: "Membership" }));
      main.append(el("ul", {}, plans.map((p) =>
        el("li", { text: `${p.name}: ${(p.price_cents / 100).toFixed(2)} ${p.currency} per ${p.interval}` }))));
    }
  }

  async function startPlayback(v, holder) {
    const r = await api("POST", `/api/videos/${encodeURIComponent(v.id)}/play`, {});
    if (!r.ok) {
      holder.append(el("div", { class: "notice" },
        r.status === 401 ? el("span", {}, "Sign in to watch this title. ", el("a", { href: "#/signin", text: "Sign in" }))
          : r.status === 402 ? "This title is for members with an active subscription or rental."
          : errorText(r)));
      return;
    }
    const video = el("video", { controls: true, playsinline: true });
    clear(holder).append(video);
    const url = r.data.manifest_url;
    const resume = r.data.resume_at || 0;
    const begin = () => { if (resume > 5) video.currentTime = resume; video.play().catch(() => {}); };
    if (window.Hls && window.Hls.isSupported()) {
      // No worker: keeps the Content-Security-Policy free of blob: scripts.
      player = new window.Hls({ enableWorker: false });
      player.loadSource(url);
      player.attachMedia(video);
      player.on(window.Hls.Events.MANIFEST_PARSED, begin);
    } else if (video.canPlayType("application/vnd.apple.mpegurl")) {
      video.src = url;
      video.addEventListener("loadedmetadata", begin, { once: true });
    } else {
      clear(holder).append(el("div", { class: "notice", text: "This browser cannot play HLS video." }));
      return;
    }
    if (state.user) {
      heartbeat = setInterval(() => {
        if (!video.paused && !video.ended) {
          api("POST", `/api/videos/${encodeURIComponent(v.id)}/progress`, { position_secs: Math.floor(video.currentTime) });
        }
      }, 15000);
    }
  }

  async function videoPage(id) {
    const r = await api("GET", `/api/videos/${encodeURIComponent(id)}`);
    clear(main);
    if (r.status === 401) { location.hash = "#/signin"; return; }
    if (!r.ok) { main.append(el("p", { class: "error", text: errorText(r) })); return; }
    const v = r.data;
    const holder = el("div", {});
    main.append(holder,
      el("h1", {}, v.title, el("span", { class: v.free ? "badge" : "badge paid", text: v.free ? "Free" : "Members" })),
      el("p", { class: "muted", text: duration(v.duration_secs) }),
      el("div", { class: "tags" }, (v.tags || []).map((t) => el("a", { class: "tag", href: `#/tag/${encodeURIComponent(t)}`, text: t }))),
      el("p", { text: v.description }));
    if (v.can_watch) {
      holder.append(el("button", { text: v.resume_at > 5 ? "Resume" : "Play", onclick: () => startPlayback(v, holder) }));
    } else {
      await startPlayback(v, holder);
    }
  }

  function authForm(kind) {
    clear(main);
    const signup = kind === "signup";
    const msg = el("p", { class: "error" });
    const email = el("input", { type: "email", required: true, autocomplete: "email" });
    const name = el("input", { type: "text", autocomplete: "name" });
    const password = el("input", { type: "password", required: true, minlength: 10, autocomplete: signup ? "new-password" : "current-password" });
    const form = el("form", { class: "stack", onsubmit: async (e) => {
      e.preventDefault();
      msg.textContent = "";
      if (signup) {
        const s = await api("POST", "/api/auth/signup", { email: email.value, password: password.value, name: name.value });
        if (!s.ok) { msg.textContent = errorText(s); return; }
      }
      const r = await api("POST", "/api/auth/login", { email: email.value, password: password.value });
      if (!r.ok) {
        msg.textContent = signup ? "If that address is new, your account is ready: sign in. If you already had an account, use its password." : errorText(r);
        return;
      }
      state.user = r.data.user; state.csrf = r.data.csrf;
      renderChrome();
      location.hash = "#/";
    } },
      el("label", {}, "Email", email),
      signup ? el("label", {}, "Name", name) : null,
      el("label", {}, signup ? "Password (10 characters or more)" : "Password", password),
      el("button", { type: "submit", text: signup ? "Create account" : "Sign in" }), msg);
    main.append(el("h1", { text: signup ? "Create your account" : "Sign in" }), form);
  }

  function claimForm(token) {
    clear(main);
    const msg = el("p", { class: "error" });
    const password = el("input", { type: "password", required: true, minlength: 10, autocomplete: "new-password" });
    main.append(el("h1", { text: "Choose your password" }),
      el("form", { class: "stack", onsubmit: async (e) => {
        e.preventDefault();
        const r = await api("POST", "/api/auth/claim", { token, password: password.value });
        if (!r.ok) { msg.textContent = r.data.field === "token" ? "This link has expired or was already used." : errorText(r); return; }
        location.hash = "#/signin";
      } }, el("label", {}, "New password (10 characters or more)", password), el("button", { type: "submit", text: "Save password" }), msg));
  }

  async function accountPage() {
    const r = await api("GET", "/api/account");
    clear(main);
    if (!r.ok) { location.hash = "#/signin"; return; }
    const a = r.data;
    main.append(el("h1", { text: "Your account" }),
      el("p", { text: `${a.user.email}${a.user.name ? ` (${a.user.name})` : ""}` }),
      el("h2", { text: "Membership" }));
    if (!a.subscriptions.length) main.append(el("p", { class: "muted", text: "No subscription." }));
    main.append(el("ul", {}, a.subscriptions.map((s) =>
      el("li", { text: `${s.plan || "Plan"}: ${s.status}${s.next_renewal_at ? `, renews ${date(s.next_renewal_at)}` : ""}` }))));
    if (a.rentals.length) {
      main.append(el("h2", { text: "Rentals" }), el("ul", {}, a.rentals.map((x) =>
        el("li", {}, el("a", { href: `#/v/${encodeURIComponent(x.video_id)}`, text: "Rented title" }), ` until ${date(x.until)}`))));
    }
    const msg = el("p", { class: "error" });
    const cur = el("input", { type: "password", required: true, autocomplete: "current-password" });
    const next = el("input", { type: "password", required: true, minlength: 10, autocomplete: "new-password" });
    main.append(el("h2", { text: "Change password" }),
      el("form", { class: "stack", onsubmit: async (e) => {
        e.preventDefault();
        const p = await api("POST", "/api/account/password", { current: cur.value, new: next.value });
        if (p.ok && p.data.csrf) state.csrf = p.data.csrf;
        msg.textContent = p.ok ? "Password changed. Other devices have been signed out." : errorText(p);
      } }, el("label", {}, "Current password", cur), el("label", {}, "New password", next), el("button", { type: "submit", text: "Change password" }), msg),
      el("h2", { text: "Sign out" }),
      el("button", { class: "secondary", text: "Sign out", onclick: async () => {
        await api("POST", "/api/auth/logout", {});
        state.user = null; state.csrf = null;
        renderChrome();
        location.hash = "#/";
      } }));
  }

  async function route() {
    stopPlayer();
    const parts = location.hash.replace(/^#\/?/, "").split("/").map(decodeURIComponent);
    switch (parts[0]) {
      case "v": return videoPage(parts[1] || "");
      case "signin": return authForm("signin");
      case "signup": return authForm("signup");
      case "claim": return claimForm(parts[1] || "");
      case "account": return accountPage();
      case "tag": return home("", parts[1] || "");
      case "search": return home(parts[1] || "", "");
      default: return home("", "");
    }
  }

  document.getElementById("search").addEventListener("submit", (e) => {
    e.preventDefault();
    const q = document.getElementById("q").value.trim();
    location.hash = q ? `#/search/${encodeURIComponent(q)}` : "#/";
  });
  window.addEventListener("hashchange", route);
  Promise.all([loadBranding(), loadSession()]).then(() => { renderChrome(); route(); });
})();
