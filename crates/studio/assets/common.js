// Shared helpers. Rule for every page: tenant data is only ever placed with
// textContent or as a property (never parsed as HTML), and links are only set
// after checking they are https.
"use strict";
window.Studio = (() => {
  const state = { csrf: null, user: null, branding: null };

  function el(tag, props, ...children) {
    const node = document.createElement(tag);
    for (const [k, v] of Object.entries(props || {})) {
      if (v === null || v === undefined || v === false) continue;
      if (k === "class") node.className = v;
      else if (k === "text") node.textContent = v;
      else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
      else if (k === "value") node.value = v;
      else if (k === "checked" || k === "disabled" || k === "hidden" || k === "required") node[k] = !!v;
      else node.setAttribute(k, String(v));
    }
    for (const c of children.flat()) {
      if (c === null || c === undefined || c === false) continue;
      node.append(c.nodeType ? c : document.createTextNode(String(c)));
    }
    return node;
  }

  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
    return node;
  }

  async function api(method, path, body, extraHeaders) {
    const headers = Object.assign({}, extraHeaders || {});
    const opts = { method, headers, credentials: "same-origin" };
    if (state.csrf && method !== "GET") headers["X-CSRF-Token"] = state.csrf;
    if (body instanceof Blob) {
      opts.body = body;
      headers["Content-Type"] = "application/octet-stream";
    } else if (body !== undefined && body !== null) {
      opts.body = JSON.stringify(body);
      headers["Content-Type"] = "application/json";
    }
    const res = await fetch(path, opts);
    let data = null;
    try { data = await res.json(); } catch (_) { /* no body */ }
    return { ok: res.ok, status: res.status, data: data || {} };
  }

  async function loadSession() {
    const r = await api("GET", "/api/session");
    state.user = r.data.user || null;
    state.csrf = r.data.csrf || null;
    return state.user;
  }

  async function loadBranding() {
    const r = await api("GET", "/api/branding");
    state.branding = r.ok ? r.data : null;
    return state.branding;
  }

  function safeLink(url) {
    return typeof url === "string" && url.startsWith("https://") ? url : null;
  }

  function duration(secs) {
    const s = Math.max(0, Math.round(secs || 0));
    const m = Math.floor(s / 60);
    return m >= 60 ? `${Math.floor(m / 60)} h ${m % 60} min` : m > 0 ? `${m} min` : `${s} s`;
  }

  function bytes(n) {
    const units = ["B", "KB", "MB", "GB", "TB"];
    let i = 0;
    let v = Number(n) || 0;
    while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
    return `${v.toFixed(i ? 1 : 0)} ${units[i]}`;
  }

  function date(ts) {
    return ts ? new Date(ts * 1000).toLocaleDateString() : "";
  }

  // Cents (or yen) to text, in the currency's own form.
  function money(amount, currency) {
    const code = currency || "USD";
    const fmt = new Intl.NumberFormat(undefined, { style: "currency", currency: code });
    return fmt.format((amount || 0) / 10 ** fmt.resolvedOptions().maximumFractionDigits);
  }

  // Names one request, so that sending it twice does it once. After a clear
  // "no" the next try is a new request; after no answer it is the same one.
  function nextId(id, r) {
    return r.data.error && r.data.error !== "payment_pending" && r.status < 500 ? requestId() : id;
  }

  function requestId() {
    return Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
  }

  function testBanner() {
    return el("div", { class: "notice testmode", role: "note" }, el("strong", { text: "TEST MODE. " }),
      "Payments here are simulated: no card is charged and no money moves. Never enter a real card number.");
  }

  const REASONS = {
    no_payment_method: "There is no payment method yet. Add one first.",
    insufficient_funds: "The card was declined: not enough funds.",
    expired_card: "The card has expired.",
    card_declined: "The card was declined.",
    provider_refused: "The payment provider refused this payment.",
  };

  const ERRORS = {
    payment_pending: "We could not confirm this payment yet. It is being finished in the background and you will not be charged twice. Look again in a minute.",
    payments_unavailable: "Payments are not available on this site yet.",
    invalid_credentials: "That email and password do not match.",
    sign_in_required: "Please sign in.",
    not_entitled: "Your account does not include this title.",
    slow_down: "Too many attempts. Wait a few minutes and try again.",
    forbidden: "You are not allowed to do that.",
    csrf: "Your session has expired. Reload the page.",
    conflict: "That already exists.",
    too_large: "That file is too large.",
    not_found: "Not found.",
    unavailable: "This site is unavailable.",
  };

  function errorText(r) {
    const d = r.data || {};
    if (d.error === "payment_failed") return REASONS[d.field] || REASONS.card_declined;
    if (d.error === "not_possible") return `That is not possible now: ${d.reason}.`;
    if (d.error === "invalid" && d.field) return `Please check: ${String(d.field).replace(/_/g, " ")}.`;
    return ERRORS[d.error] || "Something went wrong.";
  }

  return { state, el, clear, api, loadSession, loadBranding, safeLink, duration, bytes, date, errorText, money, requestId, nextId, testBanner, REASONS };
})();
