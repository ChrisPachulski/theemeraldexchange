-- Episodes by backing file. The backfill asks which episode holds a file
-- for every unchanged file (episode_holder), the show passes join episodes on
-- file_id, and the ON DELETE CASCADE from media_files looks up the child rows
-- of every pruned file; without an index each is a scan of the table.
CREATE INDEX IF NOT EXISTS idx_episodes_file ON episodes(file_id);
