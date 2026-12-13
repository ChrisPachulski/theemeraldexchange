-- checked_at is the last attempt (used to pace the sweep). A carried
-- correction can be older. Do not invent a date for a retained verdict.
ALTER TABLE channel_feed_checks ADD COLUMN verified_at TEXT;
UPDATE channel_feed_checks SET verified_at = checked_at
WHERE verdict IN ('match', 'mislabeled') AND reason IS NULL;
