-- Files named by a series-wide episode number ("One Piece - 517") that the
-- post-scan pass could not place in their folder's season. Each is checked
-- again after a cooldown rather than on every scan, so a file that stays
-- unplaced costs no TMDB request between checks.
CREATE TABLE IF NOT EXISTS absolute_episode_checks (
    file_id    INTEGER PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
    checked_at TEXT NOT NULL
);
