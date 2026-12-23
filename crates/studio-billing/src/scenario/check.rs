//! The end-to-end check: generate, run, dump, and hand the dump to the
//! independent Python oracle.

use super::*;
use crate::model::{InvoiceStatus, PeriodBasis};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// What one end-to-end check measured.
#[derive(Clone, Debug)]
pub struct CheckReport {
    pub accounts: usize,
    pub tenants: usize,
    pub invoices: usize,
    pub invoices_paid: usize,
    pub charges: usize,
    /// Sum of all successful charges, in minor units, across currencies.
    pub total_charged: i64,
    pub ledger_transactions: usize,
    pub stats: RunStats,
    pub coverage: Vec<(String, u64)>,
    /// `None` if the oracle was not run.
    pub oracle_mismatches: Option<u64>,
    pub oracle_output: String,
    pub engine_secs: f64,
    pub oracle_secs: f64,
    pub dump: PathBuf,
}

/// Where the oracle script lives.
pub fn oracle_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/oracle.py")
}

/// Write `{scenario, results}` as JSON for the oracle.
pub fn dump(sc: &Scenario, results: &Results, path: &Path) -> std::io::Result<()> {
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    serde_json::to_writer(
        w,
        &serde_json::json!({ "scenario": sc, "results": results }),
    )
    .map_err(std::io::Error::other)
}

/// Run the oracle on a dump. Returns (mismatch count, its output).
pub fn run_oracle(path: &Path) -> Result<(u64, String), String> {
    let out = Command::new("python3")
        .arg(oracle_script())
        .arg(path)
        .output()
        .map_err(|e| format!("could not start python3: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mismatches = text
        .lines()
        .find_map(|l| l.strip_prefix("ORACLE_MISMATCHES="))
        .and_then(|n| n.trim().parse::<u64>().ok())
        .ok_or_else(|| format!("oracle did not report a result:\n{text}"))?;
    Ok((mismatches, text))
}

/// Generate, run, verify the ledgers, dump, and (optionally) run the oracle.
pub fn check(params: GenParams, opts: RunOptions, out: &Path, with_oracle: bool) -> CheckReport {
    let sc = generate(params);
    let started = Instant::now();
    let output = run(&sc, opts);
    let engine_secs = started.elapsed().as_secs_f64();
    let engine = &output.engine;
    for t in engine.tenants() {
        engine
            .ledger(t.id)
            .expect("ledger")
            .verify()
            .unwrap_or_else(|e| panic!("ledger of tenant {:?}: {e}", t.id));
    }
    let mut cov: std::collections::BTreeMap<String, u64> = Default::default();
    let mut bump = |k: &str| *cov.entry(k.to_string()).or_insert(0) += 1;
    for i in engine.invoices() {
        bump(&format!(
            "invoice {} / {}",
            serde_json::to_value(i.reason).unwrap().as_str().unwrap(),
            serde_json::to_value(i.status).unwrap().as_str().unwrap()
        ));
        if i.lines
            .iter()
            .any(|l| l.kind == crate::model::LineKind::Proration)
        {
            bump("invoice with proration lines");
        }
        if i.lines.iter().any(|l| l.discount > 0) {
            bump("invoice with a discount");
        }
        if i.total < 0 {
            bump("invoice with negative total (credit to member)");
        }
        if i.credit_applied > 0 {
            bump("invoice with member credit applied");
        }
        if i.total > 0 && i.credit_applied == i.total && i.status == InvoiceStatus::Paid {
            bump("invoice paid without a charge (credit, or too small to charge)");
        }
        if i.credit_applied < 0 {
            bump("invoice collecting an earlier small amount");
        }
        if i.attempts.len() > 1 && i.status == InvoiceStatus::Paid {
            bump("invoice recovered after a failed attempt");
        }
        if i.attempts.iter().any(|a| !a.succeeded) {
            bump("invoice with at least one declined attempt");
        }
    }
    for s in engine.subscriptions() {
        bump(&format!(
            "subscription ends {}",
            serde_json::to_value(s.status).unwrap().as_str().unwrap()
        ));
        if s.periods.first().map(|p| p.basis) == Some(PeriodBasis::Imported) {
            bump("subscription imported");
        }
        if s.periods.first().map(|p| p.basis) == Some(PeriodBasis::Trial) {
            bump("subscription with trial");
        }
        if s.periods.iter().any(|p| p.basis == PeriodBasis::Void) {
            bump("subscription with void (paused/unpaid) periods");
        }
        if s.plan_history.len() > 1 {
            bump("subscription with plan change");
        }
        if matches!(s.anchor.day, 29..=31) {
            bump("subscription anchored on 29/30/31");
        }
    }
    for c in engine.charges() {
        if c.refunded() == c.amount {
            bump("charge fully refunded");
        } else if c.refunded() > 0 {
            bump("charge partly refunded");
        }
        if c.dispute.is_some() {
            bump("charge disputed");
        }
    }
    for m in engine.members() {
        if m.credit_balance < 0 {
            bump("member left owing a small amount");
        }
    }
    bump("purchases/rentals");
    *cov.get_mut("purchases/rentals").unwrap() = engine.purchases().len() as u64;
    dump(&sc, &output.results, out).expect("write dump");
    let oracle_started = Instant::now();
    let (oracle_mismatches, oracle_output) = if with_oracle {
        match run_oracle(out) {
            Ok((n, text)) => (Some(n), text),
            Err(e) => panic!("{e}"),
        }
    } else {
        (None, String::new())
    };
    CheckReport {
        accounts: sc.accounts.len(),
        tenants: sc.tenants.len(),
        invoices: engine.invoices().len(),
        invoices_paid: engine
            .invoices()
            .iter()
            .filter(|i| i.status == InvoiceStatus::Paid)
            .count(),
        charges: engine.charges().len(),
        total_charged: engine.charges().iter().map(|c| c.amount).sum(),
        ledger_transactions: output.results.tenants.iter().map(|t| t.transactions).sum(),
        stats: output.stats,
        coverage: cov.into_iter().collect(),
        oracle_mismatches,
        oracle_output,
        engine_secs,
        oracle_secs: oracle_started.elapsed().as_secs_f64(),
        dump: out.to_path_buf(),
    }
}

impl std::fmt::Display for CheckReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "accounts:             {}", self.accounts)?;
        writeln!(f, "tenants:              {}", self.tenants)?;
        writeln!(
            f,
            "invoices:             {} ({} paid)",
            self.invoices, self.invoices_paid
        )?;
        writeln!(f, "charges:              {}", self.charges)?;
        writeln!(
            f,
            "total charged:        {} minor units ({}.{:02} in mixed currencies)",
            self.total_charged,
            self.total_charged / 100,
            self.total_charged % 100
        )?;
        writeln!(f, "ledger transactions:  {}", self.ledger_transactions)?;
        writeln!(
            f,
            "commands:             {} ({} ok, {} rejected), {} replays",
            self.stats.commands,
            self.stats.commands_ok,
            self.stats.commands_rejected,
            self.stats.replays
        )?;
        writeln!(
            f,
            "webhooks:             {} applied, {} duplicate, {} parked (out of order); {} disputes",
            self.stats.webhooks_delivered,
            self.stats.webhooks_duplicate,
            self.stats.webhooks_parked,
            self.stats.disputes_opened
        )?;
        for (k, v) in &self.stats.rejected_by_kind {
            writeln!(f, "  rejected {k}: {v}")?;
        }
        for (k, v) in &self.coverage {
            writeln!(f, "  {k}: {v}")?;
        }
        match self.oracle_mismatches {
            Some(n) => writeln!(f, "mismatches vs oracle: {n}")?,
            None => writeln!(f, "mismatches vs oracle: (oracle not run)")?,
        }
        writeln!(
            f,
            "runtime:              engine {:.2}s, oracle {:.2}s",
            self.engine_secs, self.oracle_secs
        )?;
        write!(f, "dump:                 {}", self.dump.display())
    }
}
