#!/usr/bin/env python3
"""Independent reference implementation ("oracle") for studio-billing.

It shares no code with the Rust engine. It reads the JSON dump written by the
Rust scenario driver ({"scenario": ..., "results": ...}), recomputes from the
scenario alone what every account should have been invoiced and charged, what
every tenant's ledger balances should be and what every can_watch probe should
answer, and compares that with what the engine produced.

It is deliberately naive: one account at a time, walked forward through its
own timeline; dates through Python's calendar module; all rounding through
exact fractions. The rules it implements are the ones written down in
../README.md ("Rules"), not a translation of the Rust code.

Usage:
    python3 oracle.py dump.json            # compare, print ORACLE_MISMATCHES=n
    python3 oracle.py dump.json --show 17  # print what account 17 should look like
"""

import calendar
import datetime
import json
import sys
from fractions import Fraction
from math import ceil, floor

DAY = 86400

# The least Stripe charges a card, in minor units
# (https://docs.stripe.com/currencies#minimum-and-maximum-charge-amounts).
SMALLEST_CHARGE = {"usd": 50, "eur": 50, "gbp": 30, "cad": 50, "aud": 50, "jpy": 50}


# --------------------------------------------------------------------------
# Arithmetic
# --------------------------------------------------------------------------

def round_fraction(x, rule):
    """Round a non-negative exact fraction to an integer by the named rule."""
    if rule == "half_up":
        return floor(x + Fraction(1, 2))
    if rule == "half_even":
        return round(x)  # Python rounds Fractions half-to-even
    if rule == "down":
        return floor(x)
    if rule == "up":
        return ceil(x)
    raise ValueError(rule)


def half_up(num, den):
    return round_fraction(Fraction(num, den), "half_up")


def ymd_hms(ts):
    days, secs = divmod(ts, DAY)
    d = datetime.date(1970, 1, 1) + datetime.timedelta(days=days)
    return d.year, d.month, d.day, secs


def anchor_of(ts, nominal_day=None):
    y, m, d, secs = ymd_hms(ts)
    return (y, m, d if nominal_day is None else nominal_day, secs)


def anchor_boundary(anchor, months):
    """The instant `months` months after the anchor month, on the anchor's
    nominal day clamped to the length of that month, at the anchor's time."""
    y, m, day, secs = anchor
    index = y * 12 + (m - 1) + months
    yy, mm = divmod(index, 12)
    mm += 1
    dd = min(day, calendar.monthrange(yy, mm)[1])
    return calendar.timegm((yy, mm, dd, 0, 0, 0)) + secs


def plus_months(ts, months):
    return anchor_boundary(anchor_of(ts), months)


# --------------------------------------------------------------------------
# One account
# --------------------------------------------------------------------------

LEDGER_ACCOUNTS = [
    "clearing", "paid_out", "dispute_hold", "customer_credit",
    "subscription_revenue", "rental_revenue", "purchase_revenue", "refunds",
    "processor_fees", "platform_fees", "dispute_fees", "dispute_losses",
]


class Account:
    def __init__(self, scenario, tenant, books):
        self.sc = scenario
        self.tenant = tenant
        self.books = books  # tenant ledger balances, debit-positive
        self.end_of_time = scenario["end"]
        self.card = None
        self.credit = 0
        self.subs = []
        self.invoices = []
        self.charges = []
        self.purchases = []

    # ---- catalogue -------------------------------------------------------

    @staticmethod
    def list_price(prices, at):
        best = None
        for v in prices:
            if v["effective_at"] <= at:
                best = v["amount"]
        return best

    @staticmethod
    def renewal_price(prices, period_start, locked_at):
        best = None
        for v in prices:
            if v["effective_at"] <= period_start and (
                v["applies_to_existing"] or v["effective_at"] <= locked_at
            ):
                best = v["amount"]
        return best

    def plan(self, idx):
        return self.tenant["plans"][idx]

    def step(self, sub):
        return 12 if self.plan(sub["plan"])["interval"] == "year" else 1

    def make_discount(self, coupon_idx, at):
        c = self.tenant["coupons"][coupon_idx]
        return {
            "percent": c["percent_bps"],
            "fixed": c["amount_off"],
            "once": c["duration"] == "once",
            "used": False,
            "until": plus_months(at, c["months"]) if c["duration"] == "repeating" else None,
        }

    @staticmethod
    def discount_live(d, at):
        if d is None:
            return False
        if d["once"]:
            return not d["used"]
        return d["until"] is None or at < d["until"]

    @staticmethod
    def discount_amount(d, price):
        if d["percent"] is not None:
            return half_up(price * d["percent"], 10000)
        return min(d["fixed"], price)

    # ---- money -----------------------------------------------------------

    def card_works(self, at):
        c = self.card
        if c is None:
            return False
        if c["expires_at"] is not None and at >= c["expires_at"]:
            return False
        for a, b in c["decline_windows"]:
            if a <= at < b:
                return False
        return True

    def try_charge(self, amount, at):
        """Charge the card. Returns the charge record, or None if declined."""
        if not self.card_works(at):
            return None
        sim = self.sc["sim"]
        fee = half_up(amount * sim["fee_bps"], 10000) + sim["fee_fixed"]
        pf = self.tenant["platform_fee"]
        platform = round_fraction(Fraction(amount * pf["percent_bps"], 10000), pf["rounding"])
        ch = {
            "at": at, "amount": amount, "processor_fee": fee, "platform_fee": platform,
            "platform_fee_refunded": 0, "refunds": [], "dispute": None,
        }
        self.charges.append(ch)
        b = self.books
        b["clearing"] += amount - fee - platform
        b["processor_fees"] += fee
        b["platform_fees"] += platform
        return ch

    # ---- invoices --------------------------------------------------------

    def invoice(self, sub, at, reason, recurring, extra=()):
        """Bill pending prorations (+extra) and optionally a recurring period.
        recurring = (price, period_start, period_end)."""
        amounts = [a for a in sub["pending"] if a != 0] + [a for a in extra if a != 0]
        sub["pending"] = []
        total = sum(amounts)
        if recurring is not None:
            price = recurring[0]
            off = 0
            d = sub["discount"]
            if self.discount_live(d, at):
                off = self.discount_amount(d, price)
                if d["once"]:
                    d["used"] = True
            total += price - off
        if total < 0:
            # A credit note in all but name: nothing to collect.
            self.credit += -total
            applied = due = 0
        else:
            # self.credit is what the studio owes the member; below zero it is
            # what the member still owes from invoices too small to charge.
            owed = total - self.credit
            if owed <= 0:
                due = 0
                self.credit = -owed
            elif owed < SMALLEST_CHARGE[self.tenant["currency"]]:
                due = 0
                self.credit = -owed  # carried to the next invoice
            else:
                due = owed
                self.credit = 0
            applied = total - due
        inv = {
            "sub": self.subs.index(sub), "reason": reason, "created_at": at,
            "period": [recurring[1], recurring[2]] if recurring else None,
            "total": total, "credit_applied": applied, "amount_due": due,
            "status": "open", "paid_at": None, "charge": None,
        }
        self.invoices.append(inv)
        if due == 0:
            self.settle_invoice(inv, at, None)
        else:
            self.collect(inv, at)
        return inv

    def collect(self, inv, at):
        ch = self.try_charge(inv["amount_due"], at)
        if ch is None:
            return False
        self.settle_invoice(inv, at, ch)
        return True

    def settle_invoice(self, inv, at, charge):
        inv["status"] = "paid"
        inv["paid_at"] = at
        inv["charge"] = charge
        b = self.books
        if inv["total"] < 0:
            b["subscription_revenue"] += -inv["total"]
            b["customer_credit"] -= -inv["total"]
        else:
            b["subscription_revenue"] -= inv["total"]
            b["customer_credit"] += inv["credit_applied"]
            # the cash leg (amount_due) was booked by try_charge

    def write_off(self, inv, status):
        if inv["status"] == "open":
            inv["status"] = status
            self.credit += inv["credit_applied"]

    # ---- subscription life cycle ------------------------------------------

    def live(self):
        return bool(self.subs) and self.subs[-1]["status"] != "canceled"

    def new_sub(self, plan, at, status, anchor, end_months, price, discount, basis):
        end = anchor_boundary(anchor, end_months)
        sub = {
            "plan": plan, "status": status, "paused": False, "cancel_at_end": False,
            "imported_pending": basis == "imported", "anchor": anchor,
            "end_months": end_months, "start": at, "end": end, "price": price,
            "locked_at": at, "discount": discount, "pending": [],
            "periods": [], "plan_history": [(at, plan)], "open": None, "retries": 0,
            "next": None, "ended_at": None,
        }
        if basis is not None:
            sub["periods"].append({"start": at, "end": end, "basis": basis})
        self.subs.append(sub)
        return sub

    def went_well(self, sub):
        sub["status"] = "active"
        sub["open"] = None
        sub["retries"] = 0
        sub["next"] = (sub["end"], "boundary")

    def after_invoice(self, sub, inv, at):
        if inv["status"] == "paid":
            self.went_well(sub)
        else:
            sub["status"] = "past_due"
            sub["open"] = inv
            sub["retries"] = 0
            self.attempt_failed(sub, at)

    def attempt_failed(self, sub, at):
        policy = self.tenant["dunning"]
        n = sub["retries"]
        if n < len(policy["retry_days"]):
            sub["retries"] = n + 1
            sub["next"] = (at + policy["retry_days"][n] * DAY, "retry")
        elif policy["end"] == "cancel":
            self.write_off(sub["open"], "uncollectible")
            self.end_now(sub, at)
        else:
            sub["status"] = "unpaid"
            sub["next"] = (sub["end"], "boundary")

    def end_now(self, sub, at):
        if sub["open"] is not None:
            self.write_off(sub["open"], "void")
        sub["open"] = None
        sub["next"] = None
        sub["status"] = "canceled"
        sub["ended_at"] = at
        sub["pending"] = []
        if sub["periods"] and sub["periods"][-1]["end"] > at:
            sub["periods"][-1]["end"] = at

    def fresh_cycle(self, sub, at, price, extra=()):
        """Anchor resets to `at`; a whole period is billed right now."""
        if sub["periods"] and sub["periods"][-1]["end"] > at:
            sub["periods"][-1]["end"] = at
        sub["anchor"] = anchor_of(at)
        sub["end_months"] = self.step(sub)
        sub["start"] = at
        sub["end"] = anchor_boundary(sub["anchor"], sub["end_months"])
        sub["price"] = price
        inv = self.invoice(sub, at, "subscription_update", (price, at, sub["end"]), extra)
        sub["periods"].append({"start": at, "end": sub["end"], "basis": inv})
        self.after_invoice(sub, inv, at)

    def wake_if_void(self, sub, at):
        if sub["periods"] and sub["periods"][-1]["basis"] == "void":
            price = self.renewal_price(self.plan(sub["plan"])["prices"], at, sub["locked_at"])
            self.fresh_cycle(sub, at, price)

    def boundary(self, sub, at):
        if sub["cancel_at_end"]:
            if sub["open"] is not None:
                self.write_off(sub["open"], "uncollectible")
                sub["open"] = None
            if sub["pending"]:
                inv = self.invoice(sub, at, "final", None)
                self.write_off(inv, "uncollectible")
            self.end_now(sub, at)
            return
        sub["end_months"] += self.step(sub)
        start = at
        end = anchor_boundary(sub["anchor"], sub["end_months"])
        sub["start"], sub["end"] = start, end
        price = self.renewal_price(self.plan(sub["plan"])["prices"], start, sub["locked_at"])
        if sub["paused"] or sub["status"] == "unpaid":
            self.invoices.append({
                "sub": self.subs.index(sub), "reason": "subscription_cycle",
                "created_at": at, "period": [start, end], "total": price,
                "credit_applied": 0, "amount_due": price, "status": "void",
                "paid_at": None, "charge": None,
            })
            sub["periods"].append({"start": start, "end": end, "basis": "void"})
            sub["next"] = (end, "boundary")
            return
        sub["price"] = price
        sub["imported_pending"] = False
        inv = self.invoice(sub, at, "subscription_cycle", (price, start, end))
        sub["periods"].append({"start": start, "end": end, "basis": inv})
        self.after_invoice(sub, inv, at)

    def catch_up(self, until):
        """Run everything scheduled at or before `until`."""
        while self.subs:
            sub = self.subs[-1]
            if sub["next"] is None or sub["next"][0] > until:
                return
            at, what = sub["next"]
            sub["next"] = None
            if what == "boundary":
                self.boundary(sub, at)
            elif self.collect(sub["open"], at):
                self.went_well(sub)
            else:
                self.attempt_failed(sub, at)

    # ---- commands ----------------------------------------------------------

    def do(self, op):
        at = op["at"]
        self.catch_up(at)
        a = op["action"]
        kind = a["type"]
        sub = self.subs[-1] if self.subs else None
        alive = self.live()

        if kind == "set_card":
            self.card = a["card"]

        elif kind == "subscribe":
            if alive:
                return
            plan = self.plan(a["plan"])
            price = self.list_price(plan["prices"], at)
            discount = None if a["coupon"] is None else self.make_discount(a["coupon"], at)
            trial = plan["trial_days"] if a["trial_days"] is None else a["trial_days"]
            months = 12 if plan["interval"] == "year" else 1
            if trial > 0:
                trial_end = at + trial * DAY
                sub = self.new_sub(a["plan"], at, "trialing", anchor_of(trial_end), 0,
                                   price, discount, "trial")
                self.invoices.append({
                    "sub": len(self.subs) - 1, "reason": "subscription_create",
                    "created_at": at, "period": [at, trial_end], "total": 0,
                    "credit_applied": 0, "amount_due": 0, "status": "paid",
                    "paid_at": at, "charge": None,
                })
                sub["next"] = (trial_end, "boundary")
            else:
                sub = self.new_sub(a["plan"], at, "active", anchor_of(at), months,
                                   price, discount, None)
                inv = self.invoice(sub, at, "subscription_create", (price, at, sub["end"]))
                sub["periods"].append({"start": at, "end": sub["end"], "basis": inv})
                if inv["status"] == "paid":
                    self.went_well(sub)
                else:
                    sub["open"] = inv
                    self.end_now(sub, at)

        elif kind == "import":
            if alive:
                return
            renew = a["next_renewal_at"]
            if renew <= at:
                return
            if a["anchor_day"] is None:
                anchor = anchor_of(renew)
            else:
                y, m, d, _ = ymd_hms(renew)
                if d != min(a["anchor_day"], calendar.monthrange(y, m)[1]):
                    return
                anchor = anchor_of(renew, a["anchor_day"])
            price = self.list_price(self.plan(a["plan"])["prices"], at)
            sub = self.new_sub(a["plan"], at, "active", anchor, 0, price, None, "imported")
            sub["next"] = (renew, "boundary")

        elif kind == "reimport":
            renew = a["next_renewal_at"]
            if not alive or sub["status"] != "active" or not sub["imported_pending"] \
                    or renew <= at:
                return
            anchor = anchor_of(renew)
            if a["anchor_day"] is not None:
                y, m, d, _ = ymd_hms(renew)
                if d != min(a["anchor_day"], calendar.monthrange(y, m)[1]):
                    return
                anchor = anchor_of(renew, a["anchor_day"])
            if sub["plan"] != a["plan"]:
                sub["plan"] = a["plan"]
                sub["plan_history"].append((at, a["plan"]))
                sub["locked_at"] = at
                sub["price"] = self.list_price(self.plan(a["plan"])["prices"], at)
            sub["anchor"], sub["end_months"] = anchor, 0
            sub["end"] = sub["periods"][-1]["end"] = renew
            sub["next"] = (renew, "boundary")

        elif kind == "change_plan":
            if not alive or sub["plan"] == a["plan"]:
                return
            free = sub["status"] == "trialing" or (
                sub["status"] == "active" and sub["imported_pending"])
            if sub["paused"] or not (free or sub["status"] == "active"):
                return
            new_plan = self.plan(a["plan"])
            new_price = self.list_price(new_plan["prices"], at)
            same_interval = new_plan["interval"] == self.plan(sub["plan"])["interval"]
            d = sub["discount"] if self.discount_live(sub["discount"], at) else None

            def net(p):
                return p - (self.discount_amount(d, p) if d else 0)

            left = sub["end"] - at
            whole = sub["end"] - sub["start"]
            credit = half_up(net(sub["price"]) * left, whole)
            debit = half_up(net(new_price) * left, whole)
            sub["plan"] = a["plan"]
            sub["plan_history"].append((at, a["plan"]))
            sub["locked_at"] = at
            if free:
                sub["price"] = new_price
            elif same_interval:
                sub["price"] = new_price
                sub["pending"] += [x for x in (-credit, debit) if x != 0]
            else:
                self.fresh_cycle(sub, at, new_price, (-credit,))

        elif kind == "cancel":
            if not alive:
                return
            if a["immediate"]:
                self.end_now(sub, at)
            elif not sub["cancel_at_end"]:
                sub["cancel_at_end"] = True

        elif kind == "pause":
            if alive and sub["status"] == "active" and not sub["paused"] \
                    and not sub["imported_pending"]:
                sub["paused"] = True

        elif kind == "resume":
            if alive and sub["paused"]:
                sub["paused"] = False
                self.wake_if_void(sub, at)

        elif kind == "apply_coupon":
            if alive:
                sub["discount"] = self.make_discount(a["coupon"], at)

        elif kind == "pay_invoice":
            if sub is None or sub["open"] is None:
                return
            if self.collect(sub["open"], at):
                self.went_well(sub)
                self.wake_if_void(sub, at)

        elif kind == "buy":
            product = self.tenant["products"][a["product"]]
            price = self.list_price(product["prices"], at)
            ch = self.try_charge(price, at)
            if ch is None:
                return
            rental = product["rental_secs"]
            self.books["rental_revenue" if rental is not None else "purchase_revenue"] -= price
            self.purchases.append({
                "video": product["video"], "at": at,
                "until": None if rental is None else at + rental, "charge": ch,
            })

        elif kind == "refund":
            if not self.charges:
                return
            ch = self.charges[-1]
            already = sum(r[1] for r in ch["refunds"])
            want = max(1, half_up(ch["amount"] * a["bps"], 10000))
            amount = min(want, ch["amount"] - already)
            if amount <= 0 or ch["dispute"] is not None:
                return
            ch["refunds"].append((at, amount))
            b = self.books
            b["refunds"] += amount
            b["clearing"] -= amount
            pf = self.tenant["platform_fee"]
            if pf["refund_on_refund"]:
                target = round_fraction(
                    Fraction(ch["platform_fee"] * (already + amount), ch["amount"]),
                    pf["rounding"])
                back = target - ch["platform_fee_refunded"]
                ch["platform_fee_refunded"] = target
                b["clearing"] += back
                b["platform_fees"] -= back

        elif kind == "dispute":
            if not self.charges:
                return
            ch = self.charges[-1]
            amount = ch["amount"] - sum(r[1] for r in ch["refunds"])
            if ch["dispute"] is not None or amount <= 0:
                return
            sim = self.sc["sim"]
            closes = None
            if a["close_after_secs"] is not None \
                    and at + a["close_after_secs"] <= self.end_of_time:
                closes = at + a["close_after_secs"]
            ch["dispute"] = {"opened": at, "closed": closes, "won": a["won"]}
            b = self.books
            b["dispute_hold"] += amount
            b["dispute_fees"] += sim["dispute_fee"]
            b["clearing"] -= amount + sim["dispute_fee"]
            if closes is not None:
                b["dispute_hold"] -= amount
                if a["won"]:
                    back = sim["dispute_fee"] if sim["return_dispute_fee_on_win"] else 0
                    b["clearing"] += amount + back
                    b["dispute_fees"] -= back
                else:
                    b["dispute_losses"] += amount
        else:
            raise ValueError(kind)

    # ---- entitlement -------------------------------------------------------

    @staticmethod
    def charge_stands(ch, at):
        if sum(r[1] for r in ch["refunds"] if r[0] <= at) >= ch["amount"]:
            return False
        d = ch["dispute"]
        if d is not None and d["opened"] <= at:
            return d["won"] and d["closed"] is not None and d["closed"] <= at
        return True

    def can_watch(self, video, at):
        for p in self.purchases:
            if p["video"] == video and p["at"] <= at \
                    and (p["until"] is None or at < p["until"]) \
                    and self.charge_stands(p["charge"], at):
                return True
        for sub in self.subs:
            plan = None
            for since, idx in sub["plan_history"]:
                if since <= at:
                    plan = idx
            if plan is None:
                continue
            access = self.plan(plan)["access"]
            if access is not None and video not in access:
                continue
            for period in sub["periods"]:
                if not (period["start"] <= at < period["end"]):
                    continue
                basis = period["basis"]
                if basis in ("trial", "imported"):
                    return True
                if basis == "void":
                    continue
                if basis["status"] == "paid" and basis["paid_at"] <= at and (
                        basis["charge"] is None or self.charge_stands(basis["charge"], at)):
                    return True
        return False

    # ---- output in the engine's shape ----------------------------------------

    def expected(self, probes):
        def dispute_state(ch):
            d = ch["dispute"]
            if d is None:
                return "none"
            if d["closed"] is None:
                return "open"
            return "won" if d["won"] else "lost"

        return {
            "invoices": [
                {k: inv[k] for k in ("sub", "reason", "created_at", "period", "total",
                                     "credit_applied", "amount_due", "status", "paid_at")}
                for inv in self.invoices
            ],
            "charges": [
                {"at": c["at"], "amount": c["amount"], "processor_fee": c["processor_fee"],
                 "platform_fee": c["platform_fee"],
                 "platform_fee_refunded": c["platform_fee_refunded"],
                 "refunded": sum(r[1] for r in c["refunds"]),
                 "dispute": dispute_state(c)}
                for c in self.charges
            ],
            "subs": [
                {"status": s["status"], "plan": s["plan"], "ended_at": s["ended_at"]}
                for s in self.subs
            ],
            "credit_balance": self.credit,
            "probes": [self.can_watch(p["video"], p["at"]) for p in probes],
        }


def walk_account(scenario, account, books):
    acct = Account(scenario, scenario["tenants"][account["tenant"]], books)
    for op in account["ops"]:
        acct.do(op)
    acct.catch_up(scenario["end"])
    return acct


# --------------------------------------------------------------------------
# Tenants and comparison
# --------------------------------------------------------------------------

def monthly_fee_count(created_at, end):
    """First-of-month instants strictly after creation, up to and including end."""
    y, m, _, _ = ymd_hms(created_at)
    n = 0
    while True:
        m += 1
        if m == 13:
            y, m = y + 1, 1
        if calendar.timegm((y, m, 1, 0, 0, 0)) > end:
            return n
        n += 1


def main(argv):
    path = argv[1]
    with open(path) as f:
        dump = json.load(f)
    scenario, results = dump["scenario"], dump["results"]

    if len(argv) >= 4 and argv[2] == "--show":
        i = int(argv[3])
        books = {a: 0 for a in LEDGER_ACCOUNTS}
        acct = walk_account(scenario, scenario["accounts"][i], books)
        print(json.dumps({"ops": scenario["accounts"][i]["ops"],
                          "expected": acct.expected(scenario["accounts"][i]["probes"]),
                          "engine": results["accounts"][i]}, indent=1))
        return 0

    mismatches = 0
    shown = 0

    def complain(text):
        nonlocal mismatches, shown
        mismatches += 1
        if shown < 40:
            shown += 1
            print("MISMATCH " + text)

    books = [{a: 0 for a in LEDGER_ACCOUNTS} for _ in scenario["tenants"]]
    n_invoices = 0
    total_charged = 0
    for i, account in enumerate(scenario["accounts"]):
        acct = walk_account(scenario, account, books[account["tenant"]])
        want = acct.expected(account["probes"])
        got = results["accounts"][i]
        n_invoices += len(want["invoices"])
        total_charged += sum(c["amount"] for c in want["charges"])
        for field in ("invoices", "charges", "subs"):
            w, g = want[field], got[field]
            if len(w) != len(g):
                complain(f"account {i}: {len(g)} {field}, oracle expects {len(w)}")
            for j, (x, y) in enumerate(zip(w, g)):
                y = dict(y)
                if y.get("period") is not None:
                    y["period"] = list(y["period"])
                if x != y:
                    complain(f"account {i} {field}[{j}]: engine {y} oracle {x}")
        if want["credit_balance"] != got["credit_balance"]:
            complain(f"account {i}: credit balance engine {got['credit_balance']} "
                     f"oracle {want['credit_balance']}")
        for j, (x, y) in enumerate(zip(want["probes"], got["probes"])):
            if x != y:
                complain(f"account {i} probe {account['probes'][j]}: engine {y} oracle {x}")

    for t, tenant in enumerate(scenario["tenants"]):
        b = books[t]
        fixed = tenant["platform_fee"]["monthly_fixed"] * monthly_fee_count(
            tenant["created_at"], scenario["end"])
        b["platform_fees"] += fixed
        b["clearing"] -= fixed
        got = results["tenants"][t]
        paid_out = sum(p[1] for p in got["payouts"])
        if any(p[1] <= 0 for p in got["payouts"]):
            complain(f"tenant {t}: non-positive payout")
        b["paid_out"] += paid_out
        b["clearing"] -= paid_out
        if sum(b.values()) != 0:
            complain(f"tenant {t}: oracle books do not sum to zero")
        if sum(got["balances"].values()) != 0:
            complain(f"tenant {t}: engine ledger does not sum to zero")
        for name in LEDGER_ACCOUNTS:
            if b[name] != got["balances"].get(name):
                complain(f"tenant {t} {name}: engine {got['balances'].get(name)} oracle {b[name]}")

    print(f"oracle: accounts={len(scenario['accounts'])} tenants={len(scenario['tenants'])} "
          f"invoices={n_invoices} total_charged={total_charged}")
    print(f"ORACLE_MISMATCHES={mismatches}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
