-- This server's side of the Jellyfin fixtures: what is here, and under which ids.
INSERT INTO media_files (id, path, size_bytes, mtime, duration_secs, audio_tracks_json, subtitle_tracks_json, scanned_at) VALUES
  (1, '/media/films/Heat (1995)/Heat (1995).mkv', 1, 't', 10200, '[]', '[]', 't'),
  (2, '/media/films/Same Name (2001)/Same Name (2001).mkv', 2, 't', 6000, '[]', '[]', 't'),
  (3, '/media/films/Twin (2002)/Twin (2002).mkv', 3, 't', 6000, '[]', '[]', 't'),
  (4, '/media/films/Arrival (2016)/Arrival (2016).mkv', 4, 't', 6960, '[]', '[]', 't'),
  (11, '/media/tv/Severance/Season 1/S01E01.mkv', 5, 't', 3000, '[]', '[]', 't'),
  (12, '/media/tv/Severance/Season 1/S01E02.mkv', 6, 't', 3000, '[]', '[]', 't'),
  (13, '/media/tv/Severance/Season 1/S01E03.mkv', 7, 't', 3000, '[]', '[]', 't'),
  (21, '/media/tv/Renumbered/Season 1/a.mkv', 8, 't', 3000, '[]', '[]', 't'),
  (22, '/media/tv/Renumbered/Season 1/b.mkv', 9, 't', 3000, '[]', '[]', 't'),
  (23, '/media/tv/Renumbered/Season 1/c.mkv', 10, 't', 3000, '[]', '[]', 't');
INSERT INTO movies (id, tmdb_id, imdb_id, title, year, added_at, file_id, poster_path) VALUES
  (1, 949, 'tt0113277', 'Heat', 1995, 't', 1, '/heat.jpg'),
  (2, 2001, NULL, 'Same Name', 2001, 't', 2, NULL),
  (3, NULL, NULL, 'Twin', 2002, 't', 3, NULL),
  (4, 329865, 'tt2543164', 'Arrival', 2016, 't', 4, NULL);
INSERT INTO shows (id, tmdb_id, tvdb_id, imdb_id, title, year, added_at, poster_path) VALUES
  (1, 95396, 371980, 'tt11280740', 'Severance', 2022, 't', '/sev.jpg'),
  (2, 500, NULL, NULL, 'Renumbered', 2010, 't', NULL),
  (3, NULL, NULL, NULL, 'Home Videos', 2020, 't', NULL);
INSERT INTO episodes (id, show_id, season, episode, file_id) VALUES
  (1, 1, 1, 1, 11), (2, 1, 1, 2, 12), (3, 1, 1, 3, 13),
  (4, 2, 1, 1, 21), (5, 2, 1, 2, 22), (6, 2, 1, 3, 23);
