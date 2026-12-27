-- Singleton row (id = 1) storing the household's background subtitle
-- preparation schedule. When absent, the server defaults to 'inherit'
-- (following MEDIA_SUBTITLE_WINDOW, which is disabled when unset).
CREATE TABLE subtitle_schedule (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    mode TEXT NOT NULL CHECK (mode IN ('off', 'inherit', 'window')),
    window TEXT CHECK (
        (mode = 'window' AND window IS NOT NULL)
        OR (mode <> 'window' AND window IS NULL)
    ),
    updated_at TEXT NOT NULL
);
