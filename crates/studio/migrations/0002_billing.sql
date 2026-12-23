-- Billing: the engine of `crates/studio-billing`, one state per tenant, stored
-- as rows so that a command writes only what it changed.
--
-- `doc` columns are the engine's own JSON. Only `src/db/billing.rs` reads and
-- writes these tables, always through a tenant's handle.

ALTER TABLE plans ADD COLUMN trial_days INTEGER NOT NULL DEFAULT 0;

-- 1: this row records an import that the billing engine now runs. Such a row
-- grants nothing itself. 0: access given by staff.
ALTER TABLE subscriptions ADD COLUMN billed INTEGER NOT NULL DEFAULT 0;

-- What a title costs to rent or to buy. No row, or active = 0: not offered.
CREATE TABLE offers (
    tenant_id      TEXT NOT NULL,
    video_id       TEXT NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('rent', 'buy')),
    price_cents    INTEGER NOT NULL,
    currency       TEXT NOT NULL,
    rental_secs    INTEGER,
    active         INTEGER NOT NULL DEFAULT 1,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, video_id, kind),
    FOREIGN KEY (tenant_id, video_id) REFERENCES videos(tenant_id, id) ON DELETE CASCADE
);

-- One row per tenant that has used billing. `version` goes up with every
-- write, and a write names the version it read: two writers cannot both win.
CREATE TABLE billing_accounts (
    tenant_id      TEXT PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,
    version        INTEGER NOT NULL,
    -- Engine clock, row counts, ledger balances, configuration. Empty until
    -- the first command.
    head           TEXT NOT NULL,
    -- Test payments only: seconds the billing clock runs ahead.
    clock_offset   INTEGER NOT NULL DEFAULT 0
);

-- Numbered rows: plans, products, members, subscriptions, invoices, charges,
-- purchases, ledger transactions. `member` is set on everything that belongs
-- to one member.
CREATE TABLE billing_records (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    kind           TEXT NOT NULL,
    id             INTEGER NOT NULL,
    member         INTEGER,
    doc            TEXT NOT NULL,
    PRIMARY KEY (tenant_id, kind, id)
) WITHOUT ROWID;
CREATE INDEX billing_records_member ON billing_records (tenant_id, member)
    WHERE member IS NOT NULL;
CREATE INDEX billing_records_payouts ON billing_records (tenant_id, id)
    WHERE kind = 'ledger' AND json_extract(doc, '$.kind') = 'payout';

-- Keyed rows: answered requests, provider charge and dispute ids, webhook
-- events seen.
CREATE TABLE billing_index (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    kind           TEXT NOT NULL,
    key            TEXT NOT NULL,
    member         INTEGER,
    doc            TEXT NOT NULL,
    PRIMARY KEY (tenant_id, kind, key)
) WITHOUT ROWID;
CREATE INDEX billing_index_member ON billing_index (tenant_id, member)
    WHERE member IS NOT NULL;

-- Renewals, retries and monthly fees, by when they are due.
CREATE TABLE billing_jobs (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    due_at         INTEGER NOT NULL,
    job            TEXT NOT NULL,
    member         INTEGER,
    PRIMARY KEY (tenant_id, due_at, job)
) WITHOUT ROWID;
CREATE INDEX billing_jobs_member ON billing_jobs (tenant_id, member)
    WHERE member IS NOT NULL;

-- This server's ids (users, plans, offers, imported subscriptions) to the
-- engine's numbers. No foreign keys: history outlives a deleted film.
CREATE TABLE billing_links (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    kind           TEXT NOT NULL,
    key            TEXT NOT NULL,
    engine_id      INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, kind, key)
) WITHOUT ROWID;
CREATE INDEX billing_links_engine ON billing_links (tenant_id, kind, engine_id);

-- The command being carried out, written BEFORE the payment provider is
-- called and removed in the same transaction that saves its result. A row
-- found here was interrupted: it is run again, exactly as it was, before
-- anything else happens to this tenant's billing.
CREATE TABLE billing_pending (
    tenant_id      TEXT PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,
    op             TEXT NOT NULL,
    started_at     INTEGER NOT NULL
);
