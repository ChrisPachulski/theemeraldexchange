-- Spoken-language gate (src/lang_gate.rs). Sonarr's import guard trusts the
-- audio language tags, so a dub tagged eng passes it; the first place the audio
-- itself can be checked is here, after the scanner indexed the file. The
-- transcoder listens to three windows of the default audio track and media-core
-- judges the answer.
--
-- media_language_checks: one row per episode or movie file the gate has checked.
--   rule              LANGUAGE_RULE the row was judged under; a bump re-checks
--                     every file once.
--   size_bytes, mtime the file as checked; a mismatch with media_files marks
--                     the row stale and the next pass checks it again.
--   audio_stream      audio-relative index (0:a:N) of the sampled track.
--   language_tag      that track's tag as written in the file; NULL = untagged.
--   original_language the title's TMDB original language when judged; NULL =
--                     unknown. An English original turns a dub whose tag tells
--                     the truth into not_english; other originals never flag.
--   expected          whisper code the audio should speak (the tag's, or en).
--   majority          a language at least two windows were heard as, if any.
--   verdict           ok | mismatch | untagged_foreign | not_english |
--                     inconclusive | error. mismatch, untagged_foreign and
--                     not_english are flags for a person;
--                     nothing moves or unlinks a file because of one.
--   windows_json      [{start_ms, len_ms, language, probability, error}].
--   error             why the file could not be sampled; an error row is not
--                     retried until the file changes or the rule is bumped.
CREATE TABLE media_language_checks (
  file_id INTEGER PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
  rule INTEGER NOT NULL,
  size_bytes INTEGER NOT NULL,
  mtime TEXT NOT NULL,
  audio_stream INTEGER,
  language_tag TEXT,
  original_language TEXT,
  expected TEXT NOT NULL,
  majority TEXT,
  verdict TEXT NOT NULL,
  windows_json TEXT NOT NULL,
  error TEXT,
  checked_at TEXT NOT NULL
);

CREATE INDEX idx_media_language_checks_verdict ON media_language_checks(verdict);

-- TMDB original language (ISO 639-1, e.g. en) of a show or movie, filled by
-- the language gate the first time it checks one of the title's files. NULL =
-- not asked yet; '' = TMDB has none (not asked again).
ALTER TABLE shows ADD COLUMN original_language TEXT;
ALTER TABLE movies ADD COLUMN original_language TEXT;
