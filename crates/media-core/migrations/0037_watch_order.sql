-- One row per viewer and title. Server epochs are independent of device
-- clocks. AUTOINCREMENT prevents a delayed request matching an epoch reused
-- after erasure. A grant reserves an epoch, the first sample activates it.
CREATE TABLE watch_order (
    epoch INTEGER PRIMARY KEY AUTOINCREMENT,
    sub TEXT NOT NULL,
    media_kind TEXT NOT NULL CHECK (media_kind IN ('movie', 'episode', 'video')),
    media_id INTEGER NOT NULL,
    active_epoch INTEGER NOT NULL DEFAULT 0,
    last_sequence INTEGER NOT NULL DEFAULT 0,
    UNIQUE (sub, media_kind, media_id)
);
