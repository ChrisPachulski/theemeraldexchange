// Moving a customer over from Vimeo OTT. One panel, used by a studio's owner
// (admin page) and by the platform operator: `call` sends the request, `base`
// is where the routes are.
"use strict";
window.Studio.movePanel = (() => {
  const { el, clear, bytes, errorText, money } = window.Studio;
  const FOR_GOOD = 253402214400;

  const FILE_ERRORS = {
    zip: "This zip file is damaged or not a zip.", zip_entries: "This zip file holds too many files.",
    zip_password: "This zip file has a password. Make one without.", zip_link: "This zip file holds a link instead of a file.",
    zip_same_name: "This zip file holds two files of the same name.", zip_name: "A file in this zip has an unusable name.",
    name: "This file has an unusable name.", body: "This file is empty.",
    files: "Add the files of the export first.",
    customers_zone: "That is not a known time zone.", transactions_zone: "That is not a known time zone.",
    date_order_confirmed: "Please confirm the dates first.", time_zone_confirmed: "Please confirm the times first.",
  };
  const KINDS = { product: "Products", plan: "Prices", video: "Films", collection: "Collections", member: "Members", subscription: "Subscriptions", purchase: "Purchases and rentals" };
  const ONE = { product: "Product", plan: "Price", video: "Film", collection: "Collection", member: "Member", subscription: "Subscription", purchase: "Purchase" };

  // Always to the second and in UTC: this is what gets compared with Vimeo.
  const when = (ts) => ts >= FOR_GOOD ? "no end" : `${new Date(ts * 1000).toISOString().slice(0, 19).replace("T", " ")} UTC`;
  const say = (r) => (r.data.error === "invalid" && FILE_ERRORS[r.data.field]) || (r.data.error === "conflict"
    ? "Something changed since this preview. Preview again." : errorText(r));
  const sum = (o) => Object.values(o || {}).reduce((a, b) => a + b, 0);

  function table(heads, rows) {
    return el("table", { class: "stackable" }, el("thead", {}, el("tr", {}, heads.map((h) => el("th", { text: h })))),
      el("tbody", {}, rows.map((r) => el("tr", {}, r.map((c, i) => el("td", { "data-label": heads[i] }, c))))));
  }

  function list(items) {
    return el("ul", {}, items.map((i) => el("li", { text: i })));
  }

  function zoneInput(value) {
    const id = "zones";
    if (!document.getElementById(id)) {
      document.body.append(el("datalist", { id }, (Intl.supportedValuesOf ? Intl.supportedValuesOf("timeZone") : []).map((z) => el("option", { value: z }))));
    }
    return el("input", { type: "text", list: id, value: value || "", placeholder: "for example America/New_York" });
  }

  return function movePanel(root, call, base) {
    let answers = null;

    async function render(message) {
      const r = await call("GET", `${base}/move`);
      clear(root);
      if (!r.ok) { root.append(el("p", { class: "error", text: errorText(r) })); return; }
      const d = r.data;
      if (answers === null) answers = structuredClone(d.move && d.move.status !== "applied" && d.move.options.decisions ? d.move.options.decisions : d.decisions);
      root.append(el("h2", { text: "Move from Vimeo OTT" }));
      if (message) root.append(el("p", { class: "notice", role: "status", text: message }));
      root.append(el("p", { text: d.charging_here
        ? "The final export has been applied. Renewals are charged here."
        : "Nothing moved so far is charged here. Vimeo goes on charging until you apply an export marked as the final one." }));
      if (!d.move || d.move.status === "applied") {
        if (d.move) {
          root.append(el("h3", { text: `Last export, applied ${when(d.move.applied_at)}` }), ...outcome(d.move.summary.result), ...left(d.move));
          const open = questions(d.move.summary.result, d.move.summary.titles || [], "then save them.");
          const msg = el("p", { class: "error", role: "alert" });
          if (open.length) root.append(...open, el("p", {}, el("button", { text: "Save answers", onclick: async () => {
            const s = await call("PUT", `${base}/move-decisions`, answers);
            if (s.ok) { answers = null; render("Saved. What your answers settle has been taken over."); } else msg.textContent = say(s);
          } })), msg);
        }
        root.append(el("p", {}, el("button", { text: d.move ? "Move a newer export" : "Start", onclick: async () => {
          const s = await call("POST", `${base}/move`, {});
          render(s.ok ? "" : say(s));
        } })));
      } else {
        root.append(...uploads(d.move));
        if (d.move.status === "previewed") root.append(...preview(d.move));
      }
      if (sum(d.held)) await held(d);
    }

    // ---- step 1: files and settings

    function uploads(m) {
      const msg = el("p", { class: "error", role: "alert" });
      const files = el("input", { type: "file", multiple: "", "aria-label": "Files of the export", accept: ".csv,.json,.txt,.tsv,.zip" });
      const cz = zoneInput(m.options.customers_zone);
      const tz = zoneInput(m.options.transactions_zone);
      const final = el("input", { type: "checkbox", checked: m.options.cut_over });
      const go = async (button, text, f) => {
        button.disabled = true;
        msg.textContent = text;
        const bad = await f();
        if (bad) { msg.textContent = bad; button.disabled = false; }
      };
      return [
        el("h3", { text: "1. The export" }),
        el("p", { text: "Add every file Vimeo gave you: customers, transactions, products, videos and collections. A zip of them is fine." }),
        m.files.length ? table(["File", "Size"], m.files.map((f) => [f.name, bytes(f.bytes)])) : null,
        el("div", { class: "row" }, files, el("button", { class: "secondary", text: "Add files", onclick: (e) => go(e.target, "Uploading...", async () => {
          for (const f of files.files) {
            const r = await call("PUT", `${base}/move/${encodeURIComponent(m.id)}/files?name=${encodeURIComponent(f.name)}`, f);
            if (!r.ok) return `${f.name}: ${say(r)}`;
          }
          await render();
          return "";
        }) })),
        el("form", { class: "stack", onsubmit: (e) => { e.preventDefault(); go(e.submitter || e.target.querySelector("button"), "Reading the export. This changes nothing yet...", () => ask(m, cz.value, tz.value, final.checked)); } },
          el("label", {}, "Time zone of times without one, customers file", cz),
          el("label", {}, "Time zone of times without one, transactions file", tz),
          el("p", { class: "muted", text: "Leave empty if you do not know it: those dates are then held for you, not guessed." }),
          el("label", { class: "check" }, final, el("span", { text: "This is the final export. Vimeo has stopped charging, and from now on renewals are charged here." })),
          el("div", { class: "row" }, el("button", { type: "submit", text: m.status === "previewed" ? "Preview again" : "Preview" }),
            el("button", { type: "button", class: "secondary", text: "Discard", onclick: async () => {
              const r = await call("DELETE", `${base}/move/${encodeURIComponent(m.id)}`);
              answers = null;
              render(r.ok ? "Discarded. Nothing was changed." : say(r));
            } })), msg),
      ].filter(Boolean);
    }

    async function ask(m, customers, transactions, cutOver) {
      const r = await call("POST", `${base}/move/${encodeURIComponent(m.id)}/preview`, { customers_zone: customers, transactions_zone: transactions, cut_over: cutOver, decisions: answers });
      if (!r.ok) return say(r);
      await render();
      return "";
    }

    // ---- step 2: what would happen

    function outcome(o) {
      const c = o.counts || {};
      const kinds = Object.keys(KINDS).filter((k) => c[k]);
      const facts = [
        [o.renew_here, (n) => `Renewing here: ${n}, each at the exact moment it would have renewed at Vimeo.`],
        [o.cards_could_move, (n) => `Of those, with a card at Stripe that Stripe can copy to your account here: ${n}. Until it does, they are asked for a card.`],
        [o.cards_needed, (n) => `Of those, without a card here yet: ${n}.`],
        [o.access_only, (n) => `With access to the date they paid for (or were given), and never charged for it: ${n}.`],
        [o.app_store, (n) => `Of those, paying through an app store, which goes on charging them: ${n}. We never do.`],
      ].filter(([n]) => n).map(([n, f]) => f(n));
      return [
        table(["", "In your export", "Taken over", "Wait for you", "Left out by you", "New", "Changed", "The same"],
          kinds.map((k) => [KINDS[k], c[k].total - c[k].absent, c[k].live, c[k].held, c[k].dismissed, c[k].created, c[k].updated, c[k].unchanged].map(String))),
        facts.length ? list(facts) : null,
        (o.held_because || []).length ? el("div", {}, el("h4", { text: "Why things wait for you" }), list(o.held_because.map((h) => `${h.count}: ${h.says}`))) : null,
        o.absent_members && o.absent_members.length ? el("div", {}, el("h4", { text: "Members who were in an earlier export and are not in this one" }),
          el("p", { text: "They are not deleted. Their access runs to the date they paid for, and they are not charged." }), list(o.absent_members)) : null,
        o.kept_total ? el("div", {}, el("h4", { text: `Changed here since the last export, and kept: ${o.kept_total}` }), list(o.kept)) : null,
        Object.keys(o.not_represented || {}).length ? el("div", {}, el("h4", { text: "What this studio has no place for" }),
          el("p", { text: "It is kept with the moved data, but shown nowhere." }), list(Object.entries(o.not_represented).map(([k, n]) => `${n}: ${k}`))) : null,
      ].filter(Boolean);
    }

    function left(m) {
      const x = m.summary.export;
      const report = el("button", { class: "small secondary", text: "Download the full report", onclick: async () => {
        const r = await call("GET", `${base}/move/${encodeURIComponent(m.id)}/report`);
        if (!r.ok) return;
        const url = URL.createObjectURL(new Blob([JSON.stringify(r.data, null, 1)], { type: "application/json" }));
        el("a", { href: url, download: "move-report.json" }).click();
        URL.revokeObjectURL(url);
      } });
      return [
        x.complete ? null : el("p", { class: "notice", text: "This export is not complete: files or pages are missing. What is missing cannot be moved. Ask Vimeo for a new one if you can." }),
        x.left_out ? el("div", {}, el("h4", { text: `Rows of the export that cannot be moved: ${x.left_out}` }),
          table(["Where", "What", "Problem"], x.left_out_shown.map((e) => [[e.file, e.line ? `line ${e.line}` : ""].filter(Boolean).join(", "), [e.what, e.detail].filter(Boolean).join(": "), `${e.problem} ${e.why}`]))) : null,
        el("p", {}, `Damaged places repaired without guessing: ${x.repaired}. `, report),
      ].filter(Boolean);
    }

    function questions(o, titles, then) {
      if (!(o.questions || []).length) return [];
      const rows = o.questions.map((q) => {
        if (q.ask === "coupon") {
          const kind = el("select", { "aria-label": `What is ${q.code} worth?` }, [["", "I do not know yet"], ["percent", "percent off"], ["amount", "amount off"], ["none", "nothing from now on"]].map(([v, t]) => el("option", { value: v, text: t })));
          const n = el("input", { type: "number", min: 0, step: "0.01", "aria-label": `Value of ${q.code}` });
          const once = el("input", { type: "checkbox" });
          const set = () => {
            const v = Math.round(Number(n.value) * 100);
            if (kind.value === "none") answers.coupons[q.code] = {};
            else if (kind.value && v > 0) answers.coupons[q.code] = { [kind.value === "percent" ? "percent_bps" : "amount_cents"]: v, once: once.checked };
            else delete answers.coupons[q.code];
          };
          [kind, n, once].forEach((i) => i.addEventListener("change", set));
          return [`Coupon ${q.code}, used by ${q.members}`, el("div", { class: "row answer" }, kind, n, el("label", { class: "check" }, once, el("span", { text: "only the next payment" })))];
        }
        if (q.ask === "price") {
          const n = el("input", { type: "number", min: 0, step: "0.01", "aria-label": "Price" });
          const cur = el("input", { type: "text", maxlength: 3, value: q.currency || "USD", "aria-label": "Currency" });
          const set = () => {
            const code = cur.value.toUpperCase();
            let digits = 2;
            try { digits = new Intl.NumberFormat("en", { style: "currency", currency: code }).resolvedOptions().maximumFractionDigits; } catch (_) { return; }
            if (Number(n.value) > 0) answers.prices[q.plan] = { cents: Math.round(Number(n.value) * 10 ** digits), currency: code };
            else delete answers.prices[q.plan];
          };
          [n, cur].forEach((i) => i.addEventListener("change", set));
          return [`Price of ${q.name || "a product without a name"}, per ${q.interval}`, el("div", { class: "row answer" }, n, cur)];
        }
        const pick = el("select", { multiple: "", size: 5, "aria-label": `Films of ${q.name}` }, titles.map((t) => el("option", { value: t.id, text: t.title || "(no title)" })));
        pick.addEventListener("change", () => {
          const ids = Array.from(pick.selectedOptions, (x) => x.value);
          if (ids.length) answers.titles[q.product] = ids; else delete answers.titles[q.product];
        });
        return [`Which films does ${q.name || "this product"} cover? Bought or rented by ${q.members}`, pick];
      });
      return [el("h4", { text: "What the export does not say" }),
        el("p", { text: `Answer what you know, ${then} What is left open waits for you and is not made live.` }),
        table(["Question", "Your answer"], rows)];
    }

    function preview(m) {
      const x = m.summary.export;
      const o = m.summary.would;
      const dates = el("input", { type: "checkbox" });
      const zones = el("input", { type: "checkbox" });
      const msg = el("p", { class: "error", role: "alert" });
      const button = el("button", { text: "Apply", disabled: true, onclick: async () => {
        button.disabled = true;
        msg.textContent = "Applying...";
        const r = await call("POST", `${base}/move/${encodeURIComponent(m.id)}/apply`, { digest: m.digest, date_order_confirmed: dates.checked, time_zone_confirmed: zones.checked });
        if (!r.ok) { msg.textContent = say(r); button.disabled = false; return; }
        answers = null;
        render("Done. Everything below is now in this studio.");
      } });
      const ready = () => { button.disabled = !(dates.checked && zones.checked); };
      dates.addEventListener("change", ready);
      zones.addEventListener("change", ready);
      return [
        el("h3", { text: "2. What would happen" }),
        el("p", { text: "Nothing has been changed yet." }),
        ...outcome(o), ...questions(o, m.summary.titles || [], "then preview again."), ...left(m),
        el("h3", { text: "3. Check the dates" }),
        el("p", { text: "A wrong date charges people on the wrong day, and no program can notice a file that mixes both ways of writing dates. Look up two or three of these members at Vimeo." }),
        table(["File", "Rows", "Day and month", "Times without a time zone"], x.files.filter((f) => f.kind !== "ignored" && f.kind !== "manifest").map((f) => [
          f.name, String(f.rows), f.date_order ? el("span", { title: f.date_order.detail, text: f.date_order.says }) : "No dates that could be read two ways.",
          f.zones.length ? list(f.zones.map((z) => z.known ? z.detail : `Not known, held for you. ${z.detail}`)) : "None."])),
        (o.samples || []).length ? table(["Member", "Plan", "First charged here"], o.samples.map((s) => [s.email, s.plan || "", when(s.renews_at)])) : null,
        el("label", { class: "check" }, dates, el("span", { text: "I have compared dates with Vimeo: day and month are read the right way round in every file." })),
        el("label", { class: "check" }, zones, el("span", { text: "The times and time zones above are right." })),
        m.options.cut_over ? el("p", { class: "notice", text: "You marked this as the final export. After applying it, renewals are charged here. Make sure Vimeo has stopped." })
          : el("p", { class: "muted", text: "Not marked as final: applying charges nobody, now or later." }),
        el("p", {}, button), msg,
      ].filter(Boolean);
    }

    // ---- what waits for a person

    function facts(f) {
      const names = { status: "status at Vimeo", interval: "billed every", next_renewal_at: "renews", access_until: "paid until", expires_at: "until", date_hint: "date in the export", billing_platform: "billed by", coupon: "coupon", source_id: "Vimeo id", source_product_id: "Vimeo product" };
      const out = Object.entries(names).filter(([k]) => f[k]).map(([k, n]) => `${n}: ${f[k]}`);
      if (f.price_cents && f.currency) out.push(`price: ${money(f.price_cents, f.currency)}`);
      return out.join(", ");
    }

    function choices(i, plans) {
      const msg = el("div", { class: "error", role: "alert" });
      const send = async (body) => {
        const r = await call("POST", `${base}/held/${encodeURIComponent(i.kind)}/${encodeURIComponent(i.id)}`, body);
        if (r.ok) render(); else msg.textContent = r.data.field === "at" ? "The date has to be in the future, and at most two years away." : say(r);
      };
      const out = [];
      const can = (c) => i.choices.includes(c);
      if (can("accept")) {
        const nameless = i.why.some((w) => w.code === "no_title" || w.code === "no_name" || w.code === "video_no_title");
        const title = nameless ? el("input", { type: "text", placeholder: "Name", "aria-label": "Name" }) : null;
        out.push(title, el("button", { class: "small", text: "Take it over", onclick: () => send({ do: "accept", title: title ? title.value : null }) }));
      }
      if (can("access") || can("renew")) {
        const day = el("input", { type: "datetime-local", step: 1, "aria-label": "Date and time, UTC" });
        const at = () => day.value ? Math.floor(Date.parse(`${day.value}Z`) / 1000) : null;
        out.push(el("label", {}, "Date and time (UTC)", day));
        if (can("renew")) {
          const known = i.why.every((w) => !["plan_unknown", "plan_held", "price_differs_here", "frequency_unknown", "product_unknown"].includes(w.code));
          const plan = known || !plans.length ? null : el("select", { "aria-label": "Plan" }, plans.map((p) => el("option", { value: p.id, text: p.name })));
          out.push(plan, el("button", { class: "small", text: "Renew and charge from this date", onclick: () => {
            if (at() === null) { msg.textContent = "Give the date first."; return; }
            send({ do: "renew", at: at(), plan_id: plan ? plan.value : null });
          } }));
        }
        out.push(el("button", { class: "small secondary", text: "Only access until this date", onclick: () => {
          if (at() === null) { msg.textContent = "Give the date first."; return; }
          send({ do: "access", at: at() });
        } }));
      }
      out.push(el("button", { class: "small secondary", text: "Leave it out", onclick: () => {
        if (window.confirm("Leave this out for good?")) send({ do: "dismiss" });
      } }), msg);
      return el("div", { class: "row answer" }, out.filter(Boolean));
    }

    async function held(d) {
      const box = el("div", {});
      root.append(el("h3", { text: `Waiting for you: ${sum(d.held)}` }),
        el("p", { text: "None of this is charged. Access that was already paid for stays. Each line is here until you decide." }), box);
      const kind = el("select", { "aria-label": "Show" }, el("option", { value: "", text: "Everything" }), Object.keys(KINDS).filter((k) => d.held[k]).map((k) => el("option", { value: k, text: `${KINDS[k]} (${d.held[k]})` })));
      const plans = (d.plans || []).filter((p) => p.price_cents > 0);
      const body = el("div", {});
      const load = async (after) => {
        const r = await call("GET", `${base}/held?kind=${encodeURIComponent(kind.value)}&after=${encodeURIComponent(after)}`);
        if (!r.ok) { body.append(el("p", { class: "error", text: errorText(r) })); return; }
        body.append(table(["What", "Why", "Decide"], r.data.held.map((i) => [
          el("div", {}, el("strong", { text: i.name || "(no name)" }), el("div", { class: "muted", text: `${ONE[i.kind]}. ${facts(i.facts)}` })),
          list(i.why.map((w) => w.says)), choices(i, plans)])));
        if (r.data.next) {
          const more = el("button", { class: "secondary", text: "Show more", onclick: () => { more.remove(); load(r.data.next); } });
          body.append(more);
        }
      };
      kind.addEventListener("change", () => { clear(body); load(""); });
      box.append(kind, body);
      await load("");
    }

    render();
  };
})();
