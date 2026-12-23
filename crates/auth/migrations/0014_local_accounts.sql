-- 0014_local_accounts.sql — username + password credentials for `local:` subs.
--
-- A provider-less install has no WorkOS/Apple/Google/Plex to prove identity,
-- so the first-run owner claim (claim.rs) and an invite redeemed without a
-- provider (local.rs) mint a `local:<ulid>` sub with a password. This table is
-- authN only: access is still the members allowlist, so revoking the members
-- row locks the account out and the row here is kept for audit.
--
-- Additive only. `username` is stored lowercased; the UNIQUE index is what
-- stops two sign-ups racing for one name. `password_hash` is an argon2id PHC
-- string (salt and parameters inside it); the password is never stored.

CREATE TABLE IF NOT EXISTS local_accounts (
  sub            TEXT PRIMARY KEY,        -- 'local:<ulid>', the members key
  username       TEXT NOT NULL UNIQUE,    -- lowercased sign-in name
  password_hash  TEXT NOT NULL,           -- argon2id PHC string
  created_at     TEXT NOT NULL            -- ISO-8601
);
