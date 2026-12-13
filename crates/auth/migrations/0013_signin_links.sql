-- 0013_signin_links.sql — personal sign-in links.
--
-- A member (or an admin on a member's behalf) gets a one-time address,
-- <spa-origin>/tv/<CODE>. Typed into the Apple app's server address box it
-- picks the server and signs that device in as the member. A bearer
-- credential: one use, seven days, one live link per member. Only the
-- sha256 hex of the code is stored; the plaintext is shown once at mint.

CREATE TABLE IF NOT EXISTS signin_links (
  code_hash          TEXT PRIMARY KEY,
  sub                TEXT NOT NULL,
  issued_by          TEXT NOT NULL,
  username           TEXT NOT NULL,
  auth_mode          TEXT NOT NULL,
  created_at         INTEGER NOT NULL,
  expires_at         INTEGER NOT NULL,
  consumed_at        INTEGER,
  consumed_device_id TEXT,
  revoked_at         INTEGER
);
CREATE INDEX IF NOT EXISTS signin_links_by_sub ON signin_links(sub);
CREATE INDEX IF NOT EXISTS signin_links_by_expires ON signin_links(expires_at);
