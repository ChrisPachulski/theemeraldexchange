-- Which guide a tuner (antenna) channel is on.
--
-- A lineup entry carries a guide number and a station name, never a guide id,
-- so the sync matches each tuner channel to the configured XMLTV feeds
-- (tuner_epg.rs: by guide number together with callsign, name or network, or
-- by callsign and sub-channel when a feed lists no numbers) and records the
-- answer here. A channel it cannot place without guessing has no row, or a
-- row with both ids NULL, and is reported as unmatched; an admin can then set
-- manual_epg_id, which always wins and survives every sync. psip_epg_id is
-- the id the broadcast's own guide (ATSC PSIP) is stored under for a channel
-- with nothing better.
--
-- Keyed by the tuner channel's stream id (stable across rescans); its own
-- table, so a lineup re-import never touches it.
CREATE TABLE IF NOT EXISTS tuner_epg (
  stream_id      INTEGER PRIMARY KEY,
  manual_epg_id  TEXT,              -- set by hand; wins
  matched_epg_id TEXT,              -- what the last sync matched
  matched_by     TEXT,              -- how: number+callsign | number+name | number+affiliation | callsign
  updated_at     TEXT NOT NULL
);
