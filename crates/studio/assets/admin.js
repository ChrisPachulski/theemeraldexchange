// Tenant admin: videos (upload, publish), look, members, usage.
"use strict";
(() => {
  const { state, el, clear, api, loadSession, loadBranding, duration, bytes, date, errorText, money, requestId, nextId, testBanner } = window.Studio;
  const main = document.getElementById("main");
  let tab = "videos";
  let timer = null;

  function tabs() {
    const names = [["videos", "Videos"], ["look", "Look"], ["members", "Members"], ["plans", "Plans and prices"], ["billing", "Billing"], ["usage", "Usage"]];
    if (state.user.role === "owner") names.push(["move", "Move from Vimeo"]);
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
      el("td", { text: [u.billing ? STATES[u.billing] || u.billing : null, u.granted ? "given by staff" : null].filter(Boolean).join(", ") }),
      el("td", {}, u.role === "member" ? el("div", { class: "row" },
        plans.length ? el("button", { class: "small", text: "Give 30 days", onclick: async () => {
          await api("PUT", `/api/admin/members/${encodeURIComponent(u.id)}/subscription`, { plan_id: plans[0].id, status: "active", next_renewal_at: Math.floor(Date.now() / 1000) + 30 * 86400 });
          render();
        } }) : null,
        u.billing ? el("button", { class: "small secondary", text: "Billing", onclick: () => memberBilling(u.id) }) : null,
        el("button", { class: "small secondary", text: u.active ? "Disable" : "Enable", onclick: async () => {
          if (u.active && u.billing && !window.confirm("Disable this member? They can no longer sign in, and their subscription stops renewing.")) return;
          const r = await api("PATCH", `/api/admin/members/${encodeURIComponent(u.id)}`, { active: !u.active });
          if (r.ok) render(); else msg.textContent = errorText(r);
        } }),
        el("button", { class: "small secondary", text: "New password link", onclick: async () => {
          const r = await api("POST", `/api/admin/members/${encodeURIComponent(u.id)}/claim-link`, {});
          clear(msg);
          if (r.ok) msg.append("One-time link: ", el("code", { text: location.origin + r.data.claim_path }));
        } })) : null)));
    root.append(el("h2", { text: "Members" }),
      el("table", {}, el("thead", {}, el("tr", {}, ["Email", "Role", "Status", "Plan", "Actions"].map((h) => el("th", { text: h })))), el("tbody", {}, rows)), el("div", { id: "member-billing" }));
  }

  const STATES = {
    active: "subscribed", trial: "free trial", ending: "ends soon", ended: "ended", lapsed: "ended, not paid", needs_card: "needs a card",
    payment_failed: "payment failed", unpaid: "unpaid", no_card_yet: "no card yet",
  };
  const cents = (input) => input.value === "" ? null : Math.round(Number(input.value) * scale);
  let scale = 100;

  function modeNotice(b) {
    if (b.mode === "test") return testBanner();
    if (b.mode === "unavailable") return el("div", { class: "notice", text: "No payment provider is set up, so members cannot subscribe or buy yet. Plans, prices and imported renewal dates are kept." });
    return null;
  }

  async function plansTab(root) {
    const [p, b, o, v] = await Promise.all([api("GET", "/api/admin/plans"), api("GET", "/api/admin/billing"), api("GET", "/api/admin/offers"), api("GET", "/api/admin/videos")]);
    const cur = b.data.currency;
    scale = 10 ** new Intl.NumberFormat("en", { style: "currency", currency: cur }).resolvedOptions().maximumFractionDigits;
    const msg = el("p", { class: "error", role: "alert" });
    const say = (r) => { if (r.ok) render(); else msg.textContent = errorText(r); };
    const num = (value, label) => el("input", { type: "number", min: 0, step: 1 / scale, value: value === null ? "" : String(value / scale), "aria-label": label });
    const name = el("input", { type: "text", required: true });
    const price = num(null, "Price");
    const every = el("select", {}, el("option", { value: "month", text: "month" }), el("option", { value: "year", text: "year" }));
    const trial = el("input", { type: "number", min: 0, max: 365, value: "0" });
    root.append(...[modeNotice(b.data)].filter(Boolean), msg, el("h2", { text: "New plan" }), el("form", { class: "stack", onsubmit: async (e) => {
      e.preventDefault();
      say(await api("POST", "/api/admin/plans", { name: name.value, price_cents: cents(price) || 0, interval: every.value, trial_days: Number(trial.value) || 0 }));
    } }, el("label", {}, "Name", name), el("label", {}, `Price (${cur})`, price), el("label", {}, "Every", every), el("label", {}, "Free trial, days", trial), el("button", { type: "submit", text: "Create plan" })));
    root.append(el("h2", { text: "Plans" }), el("table", {}, el("thead", {}, el("tr", {}, ["Plan", "Price", "Change price", ""].map((h) => el("th", { text: h })))),
      el("tbody", {}, (p.data.plans || []).map((x) => {
        const next = num(x.price_cents, `New price of ${x.name}`);
        const all = el("input", { type: "checkbox" });
        const url = `/api/admin/plans/${encodeURIComponent(x.id)}`;
        return el("tr", {}, el("td", { text: x.name }),
          el("td", { text: `${money(x.price_cents, x.currency)} per ${x.interval}${x.trial_days ? `, ${x.trial_days} days free` : ""}` }),
          el("td", {}, next, el("label", { class: "row" }, all, " also for current members, from their next renewal"),
            el("button", { class: "small", text: "Save price", onclick: async () => say(await api("PATCH", url, { price_cents: cents(next), existing_members: all.checked })) })),
          el("td", {}, el("button", { class: "small secondary", text: x.active ? "Stop selling" : "Sell again", onclick: async () => say(await api("PATCH", url, { active: !x.active })) })));
      }))));
    const offers = o.data.offers || [];
    root.append(el("h2", { text: "Rent and buy single titles" }), el("p", { class: "muted", text: "Leave a price empty to not offer it. A new price applies to the next sale." }),
      el("table", {}, el("thead", {}, el("tr", {}, ["Title", `Rent (${cur})`, "Days", `Buy (${cur})`, ""].map((h) => el("th", { text: h })))),
        el("tbody", {}, (v.data.videos || []).filter((x) => x.access !== "free").map((x) => {
          const find = (k) => offers.find((y) => y.video_id === x.id && y.kind === k);
          const rent = num(find("rent") ? find("rent").price_cents : null, `Rental price of ${x.title}`);
          const days = el("input", { type: "number", min: 1, max: 365, value: String(find("rent") ? Math.round(find("rent").rental_secs / 86400) : 2), "aria-label": `Rental days of ${x.title}` });
          const buy = num(find("buy") ? find("buy").price_cents : null, `Purchase price of ${x.title}`);
          return el("tr", {}, el("td", { text: x.title }), el("td", {}, rent), el("td", {}, days), el("td", {}, buy),
            el("td", {}, el("button", { class: "small", text: "Save", onclick: async () => say(await api("PUT", `/api/admin/videos/${encodeURIComponent(x.id)}/pricing`, { rent_cents: cents(rent), rent_days: Number(days.value), buy_cents: cents(buy) })) })));
        }))));
  }

  async function memberBilling(id) {
    const r = await api("GET", `/api/admin/members/${encodeURIComponent(id)}/billing`);
    const root = document.getElementById("member-billing");
    clear(root);
    if (!r.ok) { root.append(el("p", { class: "error", text: errorText(r) })); return; }
    const b = r.data;
    const s = b.subscription;
    const msg = el("p", { class: "error", role: "alert" });
    root.append(el("h2", { text: `Billing: ${b.user.email}` }), msg,
      el("p", { text: s ? `${s.plan || "Plan"}, ${money(s.price_cents, b.currency)} per ${s.interval}: ${STATES[s.state] || s.state}${s.renews_at ? `, renews ${date(s.renews_at)}` : ""}` : "No subscription." }),
      el("p", { text: `Payment method: ${b.payment_method || "none"}` }));
    if (s && !s.ended_at) root.append(el("button", { class: "small secondary", text: "Cancel at period end", onclick: async () => {
      const x = await api("POST", `/api/admin/members/${encodeURIComponent(id)}/billing/cancel`, { request_id: requestId() });
      if (x.ok) memberBilling(id); else msg.textContent = errorText(x);
    } }));
    root.append(el("table", {}, el("thead", {}, el("tr", {}, ["Date", "For", "Total", "Charged", "Refunded", "Status", ""].map((h) => el("th", { text: h })))),
      el("tbody", {}, b.invoices.map((i) => {
        const left = (i.charged_cents || 0) - (i.refunded_cents || 0);
        const amount = el("input", { type: "number", min: 0, step: 1 / scale, value: String(left / scale), "aria-label": "Refund amount" });
        let rid = requestId();
        return el("tr", {}, el("td", { text: date(i.at) }), el("td", { text: `${i.kind}: ${i.description || ""}` }), el("td", { text: money(i.total_cents, b.currency) }),
          el("td", { text: money(i.charged_cents, b.currency) }), el("td", { text: money(i.refunded_cents, b.currency) }), el("td", { text: i.dispute ? `${i.status}, disputed (${i.dispute})` : i.status }),
          el("td", {}, left > 0 && !i.dispute ? el("div", { class: "row" }, amount, el("button", { class: "small secondary", text: "Refund", onclick: async () => {
            if (!cents(amount)) { msg.textContent = "Enter an amount to refund."; return; }
            if (!window.confirm(`Refund ${money(cents(amount), b.currency)}? A full refund also ends access to what it paid for.`)) return;
            const x = await api("POST", `/api/admin/members/${encodeURIComponent(id)}/billing/refund`, { charge: i.charge, amount_cents: cents(amount), request_id: rid });
            if (x.ok) { memberBilling(id); return; }
            rid = nextId(rid, x);
            msg.textContent = errorText(x);
          } })) : null));
      }))));
    root.scrollIntoView();
  }

  async function billingTab(root) {
    const [r, p] = await Promise.all([api("GET", "/api/admin/billing"), api("GET", "/api/admin/billing/payouts")]);
    const b = r.data;
    const cur = b.currency;
    scale = 10 ** new Intl.NumberFormat("en", { style: "currency", currency: cur }).resolvedOptions().maximumFractionDigits;
    const msg = el("p", { class: "error", role: "alert" });
    root.append(...[modeNotice(b)].filter(Boolean), msg);
    if (b.waiting_since) root.append(el("div", { class: "notice", text: `A payment has been waiting for the provider's answer since ${new Date(b.waiting_since * 1000).toLocaleString()}. Other billing waits until it is settled. If this lasts more than a few minutes, contact the platform operator.` }));
    if (b.clock_control && state.user.role === "owner") {
      const move = (days, label) => el("button", { class: "small", text: label, onclick: async (e) => {
        e.target.disabled = true;
        const x = await api("POST", "/api/admin/billing/clock", { days });
        if (x.ok) render(); else { msg.textContent = errorText(x); e.target.disabled = false; }
      } });
      root.append(el("div", { class: "notice testmode" }, el("p", {}, el("strong", { text: "Test clock. " }), `Billing thinks it is ${new Date(b.now * 1000).toLocaleString()}. Move it forward to watch renewals, failed cards and retries. It cannot go back.`),
        el("div", { class: "row" }, move(1, "+1 day"), move(3, "+3 days"), move(7, "+1 week"), move(31, "+1 month"))));
    }
    const t = b.totals;
    root.append(el("h2", { text: "Totals so far" }));
    if (!t) root.append(el("p", { class: "muted", text: "Nothing billed yet." }));
    else {
      const rows = [["Subscriptions", t.subscriptions_cents], ["Rentals", t.rentals_cents], ["Purchases", t.purchases_cents], ["Refunds", -t.refunds_cents],
        ["Card processing fees", -t.processor_fees_cents], ["Platform fees", -t.platform_fees_cents], ["Disputes: fees and losses", -(t.dispute_fees_cents + t.dispute_losses_cents)],
        ["Held for open disputes", -t.dispute_hold_cents], ["Member balances", t.member_credit_cents], ["Paid out to you", -t.paid_out_cents]];
      root.append(el("table", {}, el("tbody", {}, rows.map(([k, x]) => el("tr", {}, el("th", { text: k }), el("td", { text: money(x || 0, cur) }))),
        el("tr", {}, el("th", { text: "Balance" }), el("td", {}, el("strong", { text: money(t.balance_cents, cur) }))))));
      if (state.user.role === "owner" && t.balance_cents > 0 && b.mode !== "unavailable") {
        let id = requestId();
        root.append(el("button", { text: `Pay out ${money(t.balance_cents, cur)}`, onclick: async (e) => {
          e.target.disabled = true;
          const x = await api("POST", "/api/admin/billing/payouts", { request_id: id });
          if (x.ok) render(); else { id = nextId(id, x); msg.textContent = errorText(x); e.target.disabled = false; }
        } }));
      }
    }
    root.append(el("h2", { text: "Payouts" }), (p.data.payouts || []).length
      ? el("table", {}, el("tbody", {}, p.data.payouts.map((x) => el("tr", {}, el("td", { text: date(x.at) }), el("td", { text: money(x.amount_cents, cur) })))))
      : el("p", { class: "muted", text: "None yet." }));
    root.append(el("h2", { text: "Subscriptions" }), el("p", { text: Object.entries(b.subscriptions || {}).map(([k, n]) => `${STATES[k] || k}: ${n}`).join(", ") || "None yet." }),
      el("h2", { text: "Members who need attention" }), (b.attention || []).length
        ? el("table", {}, el("thead", {}, el("tr", {}, ["Member", "Why", "Period ends", ""].map((h) => el("th", { text: h })))), el("tbody", {}, b.attention.map((m) => el("tr", {},
          el("td", { text: m.email }), el("td", { text: STATES[m.state] || m.state }), el("td", { text: date(m.current_period_end) }),
          el("td", {}, el("button", { class: "small secondary", text: "Open", onclick: () => memberBilling(m.user_id) }))))))
        : el("p", { class: "muted", text: "Nobody." }), el("div", { id: "member-billing" }));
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
    else if (tab === "plans") await plansTab(root);
    else if (tab === "billing") await billingTab(root);
    else if (tab === "move") window.Studio.movePanel(root, api, "/api/admin");
    else await usageTab(root);
  }

  Promise.all([loadBranding(), loadSession()]).then(() => {
    document.getElementById("brand-name").textContent = state.branding ? state.branding.display_name : "";
    clear(document.getElementById("nav")).append(el("a", { href: "/", text: "View site" }));
    render();
  });
})();
