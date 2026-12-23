-- Moving a customer over from another platform (`crates/studio-mover`).

-- One upload of an export. Its files are on disk until it is applied or
-- discarded. `digest` covers the files, the settings and the plan read from
-- them: only what was previewed can be applied.
CREATE TABLE moves (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    id             TEXT NOT NULL,
    status         TEXT NOT NULL CHECK (status IN ('open', 'previewed', 'applied')),
    -- Time zones, answers, and whether it is the final export, as JSON.
    options        TEXT NOT NULL DEFAULT '{}',
    digest         TEXT,
    -- What the preview showed, and after applying what was done.
    summary        TEXT,
    -- The mover's own report: every repair, merge, flag and refusal.
    report         TEXT,
    created_at     INTEGER NOT NULL,
    applied_at     INTEGER,
    PRIMARY KEY (tenant_id, id)
);

CREATE TABLE move_files (
    tenant_id      TEXT NOT NULL,
    move_id        TEXT NOT NULL,
    -- The name inside the export. Never used as a path: the file on disk is
    -- called `blob`, which the server makes up.
    name           TEXT NOT NULL,
    blob           TEXT NOT NULL,
    bytes          INTEGER NOT NULL,
    sha256         TEXT NOT NULL,
    PRIMARY KEY (tenant_id, move_id, name),
    FOREIGN KEY (tenant_id, move_id) REFERENCES moves(tenant_id, id) ON DELETE CASCADE
);

-- What the owner said about the export as a whole.
CREATE TABLE move_settings (
    tenant_id      TEXT PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,
    -- Prices, coupon values, which titles a one-off product covers.
    decisions      TEXT NOT NULL DEFAULT '{}',
    -- 1: the final export has been applied, and renewals are charged here.
    -- Until then the old platform still charges, and nothing imported does.
    cut_over       INTEGER NOT NULL DEFAULT 0,
    -- The currency the first pass settled on.
    currency       TEXT
);

-- Everything ever read from an export of this customer, one row each, with
-- what became of it.
CREATE TABLE move_items (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    kind           TEXT NOT NULL,
    -- The mover's stable id.
    id             TEXT NOT NULL,
    -- For members, subscriptions and purchases: the member's id.
    owner          TEXT,
    -- live: in the server. held: waits for a person. dismissed: a person
    -- decided to leave it out.
    state          TEXT NOT NULL CHECK (state IN ('live', 'held', 'dismissed')),
    -- Why it is held, as codes.
    why            TEXT NOT NULL DEFAULT '[]',
    -- Parts of it the server has no place for, as codes.
    notes          TEXT NOT NULL DEFAULT '[]',
    -- As exported, complete, including what the server cannot hold.
    doc            TEXT NOT NULL,
    -- What was last written to the server for it. A value there that no
    -- longer equals this was changed here, and is not overwritten.
    written        TEXT NOT NULL DEFAULT '{}',
    server_id      TEXT,
    -- What a person decided for it.
    fix            TEXT,
    -- 1: not in the newest export.
    absent         INTEGER NOT NULL DEFAULT 0,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, kind, id)
) WITHOUT ROWID;
CREATE INDEX move_items_owner ON move_items (tenant_id, owner);
CREATE INDEX move_items_state ON move_items (tenant_id, state, kind, id);
