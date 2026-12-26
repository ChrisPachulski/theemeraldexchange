-- Only self-service account deletion queues work. One row per unfinished
-- step lets a process restart without replaying acknowledged sidecar calls.
CREATE TABLE account_erasure_steps (
    sub         TEXT NOT NULL REFERENCES members(sub) ON DELETE CASCADE,
    revoked_at  TEXT NOT NULL,
    step        TEXT NOT NULL,
    PRIMARY KEY (sub, step)
);

-- A re-grant, even followed by an admin revoke within the same millisecond,
-- must permanently retire the old membership's work.
CREATE TRIGGER cancel_stale_account_erasure AFTER UPDATE OF revoked_at ON members
WHEN NEW.revoked_at IS NOT OLD.revoked_at
BEGIN
    DELETE FROM account_erasure_steps WHERE sub = OLD.sub;
END;
