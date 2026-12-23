-- 0011_tuner.sql
-- The nightly on-box tuner (crates/recommender/src/tuner.rs).

-- The newest lists the gateway sent with /score, so the tuner can replay the
-- household without asking another service: 'library' (household-wide, sub ''),
-- 'rejections' (household-wide, sub '') and 'feedback' (per member). Rewritten
-- only when a list changes.
CREATE TABLE IF NOT EXISTS household_lists (
  sub    TEXT NOT NULL,
  kind   TEXT NOT NULL CHECK (kind IN ('movie','tv')),
  list   TEXT NOT NULL CHECK (list IN ('library','rejections','feedback')),
  json   TEXT NOT NULL,
  digest TEXT NOT NULL,
  ts     TEXT NOT NULL,
  PRIMARY KEY (sub, kind, list)
);

-- One row per night the tuner had something new to say. `message` is the plain
-- sentence for the owner; `state_json` is what the next night starts from.
-- `candidate_version` names an INACTIVE model_config row: nothing here, and
-- nothing that writes here, makes a config active or the challenger.
CREATE TABLE IF NOT EXISTS tuner_report (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  created_at        TEXT NOT NULL,
  status            TEXT NOT NULL,
  active_version    TEXT NOT NULL,
  candidate_version TEXT,
  message           TEXT NOT NULL,
  state_json        TEXT NOT NULL
);
