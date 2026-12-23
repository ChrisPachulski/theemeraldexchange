#!/usr/bin/env python3
"""Does the oracle have teeth?

Plants one small bug at a time in the Rust engine (a rounding rule, an
off-by-one second, a forgotten state update ...), rebuilds, re-runs a
3,000-account simulation against the oracle and reports whether the oracle
noticed. Every source file is restored afterwards, also on failure.

Run from anywhere, with CARGO_TARGET_DIR set:
    python3 crates/studio-billing/oracle/mutation_check.py

A mutant the simulation does not catch is printed as MISSED: that is a hole in
the scenario generator (or an equivalent mutant) worth looking at.
"""
import subprocess, sys, os
ROOT=os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
D=ROOT+'/crates/studio-billing/src/'
OUT=os.path.join(os.environ.get('TMPDIR','/tmp'),'studio-billing-mutation.json')
BIN=os.environ['CARGO_TARGET_DIR']+'/debug/sim_10k'
muts=[
 ('engine.rs','let credit = mul_div(net(s.current_price), remaining, total, Rounding::HalfUp);','let credit = mul_div(net(s.current_price), remaining, total, Rounding::Down);','proration credit rounds down'),
 ('engine.rs','let debit = mul_div(net(new_price), remaining, total, Rounding::HalfUp);','let debit = mul_div(new_price, remaining, total, Rounding::HalfUp);','proration debit ignores discount'),
 ('time.rs','let day = self.day.min(days_in_month(year, month));\n        Timestamp(days','let day = self.day.min(days_in_month(year, month)).min(28);\n        Timestamp(days','anchor clamps to 28'),
 ('time.rs','(year % 4 == 0 && year % 100 != 0) || year % 400 == 0','year % 4 == 0 && year % 100 != 0 && year != 2024','2024 not leap'),
 ('engine.rs','if d.once {\n                    d.consumed = true;\n                }','','once coupon never consumed'),
 ('engine.rs','let platform_fee = mul_div(amount, fee.percent_bps, BPS, fee.rounding);','let platform_fee = mul_div(amount, fee.percent_bps, BPS, Rounding::HalfUp);','platform fee always half-up'),
 ('engine.rs','&& at < r.end\n','&& at <= r.end\n','can_watch end inclusive'),
 ('engine.rs','let next = at.plus_secs(i64::from(*days) * DAY);','let next = at.plus_secs(i64::from(*days) * DAY + 1);','retry one second late'),
 ('engine.rs','inv.status = status;\n        let (member, applied) = (inv.member, inv.credit_applied);\n        self.s.members[member.idx()].credit_balance += applied;','inv.status = status;','credit not restored on write-off'),
 ('engine.rs','sub.anchor = Anchor::from_timestamp(at);\n        sub.end_months = step;','sub.end_months += step;','interval change keeps old anchor'),
 ('model.rs','self.end.is_none_or(|e| at < e)','self.end.is_none_or(|e| at <= e)','repeating coupon end inclusive'),
 ('engine.rs','.unwrap_or(sub.current_price);\n        let skip','.unwrap_or(sub.current_price);\n        let price = if at.0 % 97 == 0 { price + 1 } else { price };\n        let skip','renewal overcharges 1 cent on ~1% of renewals'),
 ('engine.rs','let target = mul_div(ch.platform_fee, refunded, ch.amount, fee.rounding);','let target = mul_div(ch.platform_fee, amount, ch.amount, fee.rounding) + ch.platform_fee_refunded;','fee refund per-refund instead of cumulative'),
 ('model.rs','.find(|p| {\n                p.effective_at <= period_start\n                    && (p.applies_to_existing || p.effective_at <= locked_at)\n            })','.find(|p| p.effective_at <= period_start)','grandfathering ignored'),
 ('engine.rs','d.status == DisputeStatus::Won && d.closed_at.is_some_and(|c| c <= at)','d.status == DisputeStatus::Won','won dispute restores access retroactively'),
 ('sim.rs','if self.expires_at.is_some_and(|e| at >= e) {','if self.expires_at.is_some_and(|e| at > e) {','card expiry off by one second'),
 ('sim.rs','.any(|(a, b)| *a <= at && at < *b)','.any(|(a, b)| *a <= at && at <= *b)','decline window end inclusive'),
 ('engine.rs','let amount_due = total.max(0) - credit_applied;','let amount_due = total.max(0);','member credit not deducted from amount due'),
 ('engine.rs','            if at > to {\n                break;\n            }','            if at >= to {\n                break;\n            }','command at the renewal second runs before the renewal'),
 ('engine.rs','if sub.cancel_at_period_end {\n            if let Some(inv) = sub.open_invoice','if sub.cancel_at_period_end && !sub.paused {\n            if let Some(inv) = sub.open_invoice','cancel at period end ignored while paused'),
 ('engine.rs','sub.current_price = price;\n        sub.imported_pending = false;','sub.imported_pending = false;','renewal does not update current price'),
 ('engine.rs','if (1..minimum).contains(&(total - a)) {','if (1..=minimum).contains(&(total - a)) {','an invoice of exactly the minimum is carried, not charged'),
 ('engine.rs','                a = total;\n            }','                a = total;\n                m.credit_balance = total;\n            }','a small amount is forgiven instead of carried'),
 ('engine.rs','        s.anchor = anchor;\n        s.end_months = 0;','        s.end_months = 0;','a corrected import keeps the old billing day'),
]
caught=0
for f,old,new,name in muts:
    p=D+f; src=open(p).read()
    if old not in src: print('PATTERN MISSING',name); continue
    open(p,'w').write(src.replace(old,new,1))
    try:
        b=subprocess.run(['cargo','build','-q','-p','studio-billing','--bin','sim_10k'],cwd=ROOT,capture_output=True,text=True)
        if b.returncode!=0: print('BUILD FAIL',name,b.stderr[-300:]); continue
        r=subprocess.run([BIN,'--accounts','3000','--out',OUT],capture_output=True,text=True)
        line=[l for l in r.stdout.splitlines() if l.startswith('mismatches')]
        n=line[0] if line else 'CRASH '+r.stderr[-200:]
        ok = line and not line[0].endswith(': 0')
        caught+=bool(ok) or (not line)
        print(('CAUGHT ' if ok or not line else 'MISSED ')+name+' -> '+n)
    finally:
        open(p,'w').write(src)
print(caught,'of',len(muts))
