-- Emerald Studio v1 schema.
--
-- Rule: every table below `tenants` carries `tenant_id` as the FIRST column of
-- its primary key, and every child references its parent with a COMPOSITE
-- foreign key (tenant_id, id), so a row can never point at another tenant's
-- row even if application code were wrong. Timestamps are unix seconds (UTC).

CREATE TABLE tenants (
    id             TEXT PRIMARY KEY,
    slug           TEXT NOT NULL UNIQUE,
    custom_domain  TEXT UNIQUE,
    status         TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'suspended')),
    created_at     INTEGER NOT NULL
);

CREATE TABLE branding (
    tenant_id      TEXT PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,
    display_name   TEXT NOT NULL,
    tagline        TEXT NOT NULL DEFAULT '',
    color_primary  TEXT NOT NULL DEFAULT '#0f766e',
    color_accent   TEXT NOT NULL DEFAULT '#f59e0b',
    color_bg       TEXT NOT NULL DEFAULT '#ffffff',
    color_text     TEXT NOT NULL DEFAULT '#111827',
    font           TEXT NOT NULL DEFAULT 'system',
    logo_mime      TEXT,
    terms_url      TEXT,
    privacy_url    TEXT,
    support_email  TEXT,
    -- 'members': only signed-in members see the catalogue. 'public': anyone on
    -- this tenant's host can browse published titles (the shop window).
    catalogue_visibility TEXT NOT NULL DEFAULT 'members'
        CHECK (catalogue_visibility IN ('members', 'public')),
    -- 'open': anyone on this tenant's host can create a member account.
    -- 'invite': accounts are created by staff (or the import) only.
    signup_mode    TEXT NOT NULL DEFAULT 'open' CHECK (signup_mode IN ('open', 'invite')),
    updated_at     INTEGER NOT NULL
);

CREATE TABLE users (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    id             TEXT NOT NULL,
    source_id      TEXT,
    email          TEXT NOT NULL,
    name           TEXT NOT NULL DEFAULT '',
    role           TEXT NOT NULL CHECK (role IN ('owner', 'staff', 'member')),
    password_hash  TEXT,
    status         TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled')),
    created_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, id),
    UNIQUE (tenant_id, email),
    UNIQUE (tenant_id, source_id)
);

CREATE TABLE sessions (
    tenant_id      TEXT NOT NULL,
    token_hash     TEXT NOT NULL,
    user_id        TEXT NOT NULL,
    csrf_token     TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, token_hash),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE
);

-- One-time "set your password" links for imported or staff-created members.
CREATE TABLE claim_tokens (
    tenant_id      TEXT NOT NULL,
    token_hash     TEXT NOT NULL,
    user_id        TEXT NOT NULL,
    expires_at     INTEGER NOT NULL,
    used_at        INTEGER,
    PRIMARY KEY (tenant_id, token_hash),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE
);

CREATE TABLE videos (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    id             TEXT NOT NULL,
    source_id      TEXT,
    title          TEXT NOT NULL,
    description    TEXT NOT NULL DEFAULT '',
    access         TEXT NOT NULL DEFAULT 'paid' CHECK (access IN ('free', 'paid')),
    state          TEXT NOT NULL DEFAULT 'draft' CHECK (state IN ('draft', 'published')),
    publish_at     INTEGER,
    media_status   TEXT NOT NULL DEFAULT 'none'
        CHECK (media_status IN ('none', 'uploaded', 'queued', 'processing', 'ready', 'failed')),
    duration_secs  INTEGER NOT NULL DEFAULT 0,
    storage_bytes  INTEGER NOT NULL DEFAULT 0,
    has_thumb      INTEGER NOT NULL DEFAULT 0,
    renditions     TEXT NOT NULL DEFAULT '',
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, id),
    UNIQUE (tenant_id, source_id)
);

CREATE TABLE video_tags (
    tenant_id      TEXT NOT NULL,
    video_id       TEXT NOT NULL,
    tag            TEXT NOT NULL,
    PRIMARY KEY (tenant_id, video_id, tag),
    FOREIGN KEY (tenant_id, video_id) REFERENCES videos(tenant_id, id) ON DELETE CASCADE
);

CREATE TABLE collections (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    id             TEXT NOT NULL,
    source_id      TEXT,
    title          TEXT NOT NULL,
    description    TEXT NOT NULL DEFAULT '',
    kind           TEXT NOT NULL DEFAULT 'collection' CHECK (kind IN ('collection', 'series')),
    state          TEXT NOT NULL DEFAULT 'draft' CHECK (state IN ('draft', 'published')),
    position       INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, id),
    UNIQUE (tenant_id, source_id)
);

CREATE TABLE collection_items (
    tenant_id      TEXT NOT NULL,
    collection_id  TEXT NOT NULL,
    video_id       TEXT NOT NULL,
    position       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, collection_id, video_id),
    FOREIGN KEY (tenant_id, collection_id) REFERENCES collections(tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, video_id) REFERENCES videos(tenant_id, id) ON DELETE CASCADE
);

CREATE TABLE plans (
    tenant_id      TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    id             TEXT NOT NULL,
    source_id      TEXT,
    name           TEXT NOT NULL,
    price_cents    INTEGER NOT NULL DEFAULT 0,
    currency       TEXT NOT NULL DEFAULT 'USD',
    interval       TEXT NOT NULL DEFAULT 'month' CHECK (interval IN ('month', 'year', 'once')),
    active         INTEGER NOT NULL DEFAULT 1,
    created_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, id),
    UNIQUE (tenant_id, source_id)
);

CREATE TABLE subscriptions (
    tenant_id      TEXT NOT NULL,
    id             TEXT NOT NULL,
    source_id      TEXT,
    user_id        TEXT NOT NULL,
    plan_id        TEXT NOT NULL,
    status         TEXT NOT NULL CHECK (status IN ('active', 'past_due', 'canceled')),
    -- Next renewal instant. An active subscription whose renewal instant has
    -- passed stops granting access (the billing engine moves it forward).
    next_renewal_at INTEGER,
    created_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, id),
    UNIQUE (tenant_id, source_id),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, plan_id) REFERENCES plans(tenant_id, id) ON DELETE CASCADE
);

CREATE TABLE rentals (
    tenant_id      TEXT NOT NULL,
    user_id        TEXT NOT NULL,
    video_id       TEXT NOT NULL,
    until          INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, user_id, video_id),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, video_id) REFERENCES videos(tenant_id, id) ON DELETE CASCADE
);

CREATE TABLE jobs (
    tenant_id      TEXT NOT NULL,
    id             TEXT NOT NULL,
    video_id       TEXT NOT NULL,
    kind           TEXT NOT NULL DEFAULT 'package',
    status         TEXT NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'running', 'done', 'failed')),
    error          TEXT,
    attempts       INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL,
    started_at     INTEGER,
    finished_at    INTEGER,
    PRIMARY KEY (tenant_id, id),
    FOREIGN KEY (tenant_id, video_id) REFERENCES videos(tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX jobs_queue ON jobs (status, created_at);

CREATE TABLE watch_progress (
    tenant_id      TEXT NOT NULL,
    user_id        TEXT NOT NULL,
    video_id       TEXT NOT NULL,
    position_secs  INTEGER NOT NULL DEFAULT 0,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, user_id, video_id),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, video_id) REFERENCES videos(tenant_id, id) ON DELETE CASCADE
);

-- Billable usage, one row per tenant per UTC day. Storage is not here: it is
-- the live SUM(videos.storage_bytes).
CREATE TABLE usage_daily (
    tenant_id        TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    day              TEXT NOT NULL,
    bandwidth_bytes  INTEGER NOT NULL DEFAULT 0,
    watched_seconds  INTEGER NOT NULL DEFAULT 0,
    plays            INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, day)
);
