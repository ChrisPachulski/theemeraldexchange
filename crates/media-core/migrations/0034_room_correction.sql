-- Room correction (src/routes/room.rs, crates/room-correction). A session is
-- one round of measuring; solving it makes a profile that films can be played
-- through. Every signed-in member sees both; only the maker (sub) or an admin
-- changes or deletes them.
--
-- room_profiles:
--   corrects    0 = nothing beat the untouched sound; films play as before.
--   report_json {seats, curve} as the API returns them.
--   filters     little-endian f32, one filter of `taps` samples at 48 kHz per
--               [input, output] in pairs_json; absent pairs are silent. NULL
--               when corrects = 0.
CREATE TABLE room_profiles (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  sub TEXT NOT NULL,
  name TEXT NOT NULL,
  layout TEXT NOT NULL CHECK (layout IN ('2.0', '5.1', '7.1')),
  created_at TEXT NOT NULL,
  corrects INTEGER NOT NULL,
  report_json TEXT NOT NULL,
  taps INTEGER NOT NULL,
  latency_samples INTEGER NOT NULL,
  pairs_json TEXT NOT NULL,
  filters BLOB
);

-- Sessions and their captures are deleted a day after created_at (unix
-- seconds).
--   verify_profile the profile its test programme plays through, if any.
--   captures_rev   counts accepted captures; the solve is redone only when it
--                  is past solved_rev, so a client that lost the answer to a
--                  long solve can simply ask again.
CREATE TABLE room_sessions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  sub TEXT NOT NULL,
  name TEXT NOT NULL,
  layout TEXT NOT NULL CHECK (layout IN ('2.0', '5.1', '7.1')),
  created_at INTEGER NOT NULL,
  verify_profile INTEGER REFERENCES room_profiles(id) ON DELETE CASCADE,
  captures_rev INTEGER NOT NULL DEFAULT 0,
  solved_profile INTEGER REFERENCES room_profiles(id) ON DELETE SET NULL,
  solved_rev INTEGER
);

CREATE INDEX idx_room_sessions_created ON room_sessions(created_at);

-- Accepted captures only. responses: per speaker a little-endian u32 sample
-- count, then that many f32 at 48 kHz.
CREATE TABLE room_captures (
  session_id INTEGER NOT NULL REFERENCES room_sessions(id) ON DELETE CASCADE,
  seat INTEGER NOT NULL,
  spot INTEGER NOT NULL,
  responses BLOB NOT NULL,
  PRIMARY KEY (session_id, seat, spot)
);
