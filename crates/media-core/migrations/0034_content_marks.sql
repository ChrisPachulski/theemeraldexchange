-- Family filters: content marks ("skip or mute, never an altered copy").
--
-- A content mark is a span of a TITLE that a viewer may want skipped or muted
-- (violence, sex, language, flashing). Unlike the intro/credits markers of
-- 0004 (at most one span per type) a title carries MANY marks, so they live in
-- their own table keyed by a surrogate id. Marks are title-scoped, shared by
-- every viewer; what a person does with them is their gateway policy.
--
-- `source` separates the analyzer's output ('detected', replaced wholesale on
-- every re-analysis) from an admin's hand corrections ('manual', which a
-- re-analysis must never remove). `action` is the suggestion: 'skip' seeks
-- past the span, 'mute' silences it while the picture continues.
--
-- `status` is the gate on playback: only 'approved' marks are ever sent to a
-- player. Detected scenes start as 'suggested' and wait for an admin
-- (AUTO_CATEGORIES in routes/content_marks.rs lists the exceptions); manual
-- marks are always 'approved'. `reviewed_at` is set once an admin has decided
-- on or adjusted a mark, which is what a re-analysis must keep.
CREATE TABLE content_marks (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  media_kind TEXT NOT NULL CHECK (media_kind IN ('movie','episode')),
  media_id   INTEGER NOT NULL,
  category   TEXT NOT NULL CHECK (category IN ('violence','sex','language','flashing')),
  level      INTEGER NOT NULL CHECK (level BETWEEN 1 AND 3),
  start_ms   INTEGER NOT NULL CHECK (start_ms >= 0),
  end_ms     INTEGER NOT NULL CHECK (end_ms > start_ms),
  action     TEXT NOT NULL CHECK (action IN ('skip','mute')),
  source     TEXT NOT NULL DEFAULT 'detected' CHECK (source IN ('detected','manual')),
  confidence REAL,
  detector   TEXT,
  note       TEXT,
  status      TEXT NOT NULL CHECK (status IN ('suggested','approved','rejected')),
  reviewed_at TEXT,
  created_at TEXT NOT NULL
);

CREATE INDEX content_marks_by_item ON content_marks(media_kind, media_id, start_ms);

-- One row per analyzed title. Its absence means "this film has not been
-- checked", which the client must say rather than imply the film is clean.
-- `by_ear`: swearing was found by listening alone (no subtitles), which misses
-- more, and the player says so. `checked` lists the categories that were really looked at (comma-separated):
-- a film without subtitles is not checked for language, say. `reviewed` lists
-- the ones an admin has signed off since that analysis (same format).
CREATE TABLE content_analysis (
  media_kind       TEXT NOT NULL CHECK (media_kind IN ('movie','episode')),
  media_id         INTEGER NOT NULL,
  analyzer_version TEXT NOT NULL,
  analyzed_at      TEXT NOT NULL,
  duration_ms      INTEGER NOT NULL,
  analysis_secs    REAL,
  by_ear           INTEGER NOT NULL DEFAULT 0 CHECK (by_ear IN (0, 1)),
  checked          TEXT NOT NULL,
  reviewed         TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (media_kind, media_id)
);

-- A viewer's "you missed one" / "that cut was wrong" report, kept with the
-- reporting member's sub so an admin can weigh and follow up on it.
CREATE TABLE content_reports (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  sub         TEXT NOT NULL,
  media_kind  TEXT NOT NULL CHECK (media_kind IN ('movie','episode')),
  media_id    INTEGER NOT NULL,
  kind        TEXT NOT NULL CHECK (kind IN ('missed','wrong_cut')),
  position_ms INTEGER NOT NULL CHECK (position_ms >= 0),
  category    TEXT CHECK (category IN ('violence','sex','language','flashing')),
  created_at  TEXT NOT NULL
);

CREATE INDEX content_reports_by_item ON content_reports(media_kind, media_id);
CREATE INDEX content_reports_by_sub ON content_reports(sub, media_kind, media_id);
