// The storefront: browse, sign up, sign in, watch, account.
"use strict";
(() => {
  const { state, el, clear, api, loadSession, loadBranding, safeLink, duration, date, errorText, money, requestId, nextId, testBanner, REASONS } = window.Studio;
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
      main.append(el("div", { class: "grid" }, plans.map((p) => el("div", { class: "card body" },
        el("div", { class: "title", text: p.name }),
        el("div", { text: `${money(p.price_cents, p.currency)}${p.interval === "once" ? "" : ` per ${p.interval}`}` }),
        p.trial_days ? el("div", { class: "muted", text: `${p.trial_days} days free` }) : null,
        p.for_sale ? el("a", { class: "btn", href: state.user ? `#/join/${encodeURIComponent(p.id)}` : "#/signin", text: "Choose" }) : null))));
    }
  }

  async function startPlayback(v, holder) {
    const r = await api("POST", `/api/videos/${encodeURIComponent(v.id)}/play`, {});
    if (!r.ok) {
      holder.append(el("div", { class: "notice" },
        r.status === 401 ? el("span", {}, "Sign in to watch this title. ", el("a", { href: "#/signin", text: "Sign in" }))
          : r.status === 402 ? "This title is for members with an active subscription or rental."
          : errorText(r)));
      if (r.status === 401 || r.status === 402) holder.append(offerButtons(v));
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

  function offerButtons(v) {
    return el("div", { class: "row" }, (v.offers || []).map((o) =>
      el("a", { class: "btn", href: state.user ? `#/get/${encodeURIComponent(v.id)}/${o.kind}` : "#/signin",
        text: o.kind === "rent" ? `Rent for ${Math.round(o.rental_secs / 86400)} days: ${money(o.price_cents, o.currency)}` : `Buy: ${money(o.price_cents, o.currency)}` })),
      el("a", { class: "btn", href: "#/", text: "See membership" }));
  }

  // Choosing how to pay. There is no field for a card number on this site: in
  // test mode one picks a pretend card; a real provider brings its own form.
  function cardPicker(b) {
    if (!b.test_cards) return null;
    const pick = el("select", { "aria-label": "Test card" },
      b.payment_method ? el("option", { value: "", text: `Keep: ${b.payment_method}` }) : null,
      b.test_cards.map((c) => el("option", { value: c.token, text: c.label })));
    return pick;
  }

  async function saveCard(pick) {
    if (!pick || !pick.value) return { ok: true };
    return api("PUT", "/api/billing/payment-method", { payment_method: pick.value });
  }

  // One checkout for everything: what it costs, the card, one button.
  function checkout(b, title, lines, button, send, done) {
    clear(main);
    main.append(el("h1", { text: title }));
    if (b.mode === "unavailable") { main.append(el("div", { class: "notice", text: errorText({ data: { error: "payments_unavailable" } }) })); return; }
    if (b.mode === "test") main.append(testBanner());
    const pick = cardPicker(b);
    const msg = el("p", { class: "error", role: "alert" });
    let id = requestId();
    const go = el("button", { type: "submit", text: button });
    main.append(el("form", { class: "stack", onsubmit: async (e) => {
      e.preventDefault();
      go.disabled = true;
      msg.textContent = "";
      const c = await saveCard(pick);
      const r = c.ok ? await send(id) : c;
      if (r.ok) { done(); return; }
      id = nextId(id, r);
      msg.textContent = errorText(r);
      go.disabled = false;
    } }, lines.map((t) => el("p", { text: t })), pick ? el("label", {}, "Pay with", pick) : null, go, msg));
  }

  async function joinPage(planId) {
    const [c, r] = await Promise.all([api("GET", "/api/catalogue"), api("GET", "/api/billing")]);
    if (r.status === 401) { location.hash = "#/signin"; return; }
    const p = (c.data.plans || []).find((x) => x.id === planId);
    if (!r.ok || !p) { clear(main).append(el("p", { class: "error", text: errorText(r.ok ? { data: { error: "not_found" } } : r) })); return; }
    const b = r.data;
    const s = b.subscription;
    const price = `${money(p.price_cents, p.currency)} per ${p.interval}`;
    const toAccount = () => { location.hash = "#/account"; };
    if (s && !s.ended_at) {
      if (s.plan_id === p.id) { toAccount(); return; }
      const same = s.interval === p.interval;
      checkout(b, `Change to ${p.name}`, [
        `From ${s.plan} to ${p.name}, ${price}.`,
        s.trial || s.imported ? "Nothing is charged now. The new price applies from your first payment."
          : same ? "Nothing is charged now. The difference for the rest of this period is added to your next invoice."
            : "You are charged for a full new period now, less the unused part of the current one.",
      ], "Change plan", (id) => api("PATCH", "/api/billing/subscription", { plan_id: p.id, request_id: id }), toAccount);
      return;
    }
    checkout(b, `Join: ${p.name}`, [
      p.trial_days && !s ? `Free for ${p.trial_days} days, then ${price}. Cancel before then and you pay nothing.` : `${price}, charged now and then every ${p.interval} until you cancel.`,
    ], p.trial_days && !s ? "Start free trial" : "Subscribe and pay",
    (id) => api("POST", "/api/billing/subscription", { plan_id: p.id, request_id: id }), toAccount);
  }

  async function getPage(videoId, kind) {
    const [v, r] = await Promise.all([api("GET", `/api/videos/${encodeURIComponent(videoId)}`), api("GET", "/api/billing")]);
    if (r.status === 401) { location.hash = "#/signin"; return; }
    const o = (v.data.offers || []).find((x) => x.kind === kind);
    if (!o) { clear(main).append(el("p", { class: "error", text: "This title is not sold that way." })); return; }
    const price = money(o.price_cents, o.currency);
    const line = kind === "rent" ? `Watch it for ${Math.round(o.rental_secs / 86400)} days from now: ${price}, charged once.` : `Yours to watch for good: ${price}, charged once.`;
    checkout(r.data, `${kind === "rent" ? "Rent" : "Buy"}: ${v.data.title}`, [line], `Pay ${price}`,
      (id) => api("POST", `/api/videos/${encodeURIComponent(videoId)}/buy`, { kind, request_id: id }),
      () => { location.hash = `#/v/${encodeURIComponent(videoId)}`; });
  }

  const STATES = {
    active: "Active", trial: "Free trial", ending: "Ends soon", paused: "Paused", ended: "Ended", lapsed: "Ended: not paid",
    needs_card: "Needs a card", payment_failed: "Payment failed", unpaid: "Unpaid",
  };

  function subscriptionBox(b, refresh) {
    const s = b.subscription;
    if (!s) return el("p", { class: "muted" }, "No subscription. ", b.mode === "unavailable" ? null : el("a", { href: "#/", text: "See plans" }));
    const box = el("div", { class: "card body" });
    const msg = el("p", { class: "error", role: "alert" });
    const act = (label, cls, fn) => el("button", { class: cls, text: label, onclick: async (e) => {
      e.target.disabled = true;
      const r = await fn();
      if (r.ok) refresh(); else { id = nextId(id, r); msg.textContent = errorText(r); e.target.disabled = false; }
    } });
    let id = requestId();
    box.append(el("div", {}, el("strong", { text: s.plan || "Plan" }), el("span", { class: "badge", text: STATES[s.state] || s.state })),
      el("p", { text: `${money(s.price_cents, b.currency)} per ${s.interval}` }));
    if (s.renews_at && !s.amount_due_cents) box.append(el("p", { text: `${s.trial || s.imported ? "First payment here" : "Renews"} on ${date(s.renews_at)}.` }));
    if (s.state === "ending") box.append(el("p", { text: `You can watch until ${date(s.current_period_end)}. It does not renew.` }));
    if (s.ended_at) {
      box.append(el("p", { text: s.state === "lapsed" ? `Ended on ${date(s.ended_at)} because the payment could not be collected. You owe nothing.` : `Ended on ${date(s.ended_at)}.` }),
        b.mode === "unavailable" ? null : el("a", { class: "btn", href: "#/", text: "Join again" }));
    }
    if (b.needs_payment_method && !s.amount_due_cents && s.renews_at) {
      box.append(el("div", { class: "notice", text: `Add a payment method before ${date(s.renews_at)} to keep watching.` }));
    }
    if (s.amount_due_cents) {
      box.append(el("div", { class: "notice" },
        el("p", { text: `${money(s.amount_due_cents, b.currency)} could not be collected. ${REASONS[s.last_failure] || ""}` }),
        s.next_attempt_at ? el("p", { text: `We try again on ${date(s.next_attempt_at)}. You can also pay now to go on watching at once.` }) : null,
        b.payment_method ? act(`Pay ${money(s.amount_due_cents, b.currency)} now`, "", () => api("POST", "/api/billing/pay", { request_id: id })) : null));
    }
    if (!s.ended_at && s.state !== "ending") {
      box.append(el("div", { class: "row" },
        b.mode === "unavailable" || s.amount_due_cents ? null : el("a", { class: "btn", href: "#/", text: "Change plan" }),
        act("Cancel subscription", "secondary", () => window.confirm(s.amount_due_cents ? "Cancel now? The unpaid invoice is dropped." : `Cancel? You can still watch until ${date(s.current_period_end)}.`)
          ? api("POST", "/api/billing/subscription/cancel", { now: !!s.amount_due_cents, request_id: id }) : Promise.resolve({ ok: true }))));
    }
    box.append(msg);
    return box;
  }

  function cardBox(b, refresh) {
    if (b.mode === "unavailable") return el("p", { class: "muted", text: "Payments are not available on this site yet." });
    const pick = cardPicker(b);
    const msg = el("p", { class: "error", role: "alert" });
    return el("form", { class: "stack", onsubmit: async (e) => {
      e.preventDefault();
      const r = await saveCard(pick);
      if (r.ok) refresh(); else msg.textContent = errorText(r);
    } }, el("p", { text: b.payment_method ? `Now: ${b.payment_method}` : "No payment method yet." }),
      pick ? el("label", {}, "Test card", pick) : null, el("button", { type: "submit", class: "secondary", text: "Save payment method" }), msg);
  }

  function invoiceTable(list, currency) {
    if (!list.length) return el("p", { class: "muted", text: "No invoices yet." });
    const what = { subscription: "", rental: "Rental: ", purchase: "Purchase: " };
    const note = (i) => i.dispute ? `disputed (${i.dispute})`
      : i.refunded_cents ? `refunded ${money(i.refunded_cents, currency)}`
        : i.status === "paid" && i.total_cents > 0 && !i.charged_cents && i.from_balance_cents > 0 ? "nothing charged: covered by your balance, or too small and added to the next invoice" : "";
    const heads = ["No.", "Date", "For", "Total", "Charged", "Status"];
    const row = (...cells) => el("tr", {}, cells.map((c, i) => el("td", { "data-label": heads[i] }, c)));
    return el("table", { class: "stackable" }, el("thead", {}, el("tr", {}, heads.map((h) => el("th", { text: h })))),
      el("tbody", {}, list.map((i) => row(String(i.number), date(i.at), `${what[i.kind] || ""}${i.description || ""}`,
        money(i.total_cents, currency), money(i.charged_cents, currency),
        el("div", {}, i.status, note(i) ? el("div", { class: "muted", text: note(i) }) : null)))));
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
    const [r, bill, inv] = await Promise.all([api("GET", "/api/account"), api("GET", "/api/billing"), api("GET", "/api/billing/invoices")]);
    clear(main);
    if (!r.ok) { location.hash = "#/signin"; return; }
    const a = r.data;
    main.append(el("h1", { text: "Your account" }),
      el("p", { text: `${a.user.email}${a.user.name ? ` (${a.user.name})` : ""}` }),
      el("h2", { text: "Membership" }));
    if (bill.ok) {
      if (bill.data.mode === "test") main.append(testBanner());
      main.append(subscriptionBox(bill.data, accountPage));
      if (bill.data.purchases.length) {
        main.append(el("h2", { text: "Your titles" }), el("ul", {}, bill.data.purchases.map((x) =>
          el("li", {}, el("a", { href: `#/v/${encodeURIComponent(x.video_id)}`, text: x.kind === "rent" ? "Rented title" : "Bought title" }), x.until ? ` until ${date(x.until)}` : ""))));
      }
      main.append(el("h2", { text: "Payment method" }), cardBox(bill.data, accountPage),
        el("h2", { text: "Invoices" }), invoiceTable(inv.data.invoices || [], bill.data.currency));
      if (a.subscriptions.length) main.append(el("h2", { text: "Access given by the studio" }));
    }
    main.append(el("ul", {}, a.subscriptions.map((s) =>
      el("li", { text: `${s.plan || "Plan"}: ${s.status}${s.next_renewal_at ? `, until ${date(s.next_renewal_at)}` : ""}` }))));
    if (a.rentals.length) {
      main.append(el("h2", { text: "Rentals" }), el("ul", {}, a.rentals.map((x) =>
        el("li", {}, el("a", { href: `#/v/${encodeURIComponent(x.video_id)}`, text: x.until >= 253402214400 ? "Bought title" : "Rented title" }), x.until >= 253402214400 ? "" : ` until ${date(x.until)}`))));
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
      case "join": return joinPage(parts[1] || "");
      case "get": return getPage(parts[1] || "", parts[2] || "");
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
