-- The panel's shared offline.png is an NFL shield, even for hockey games.
-- Reuse an actual NHL image from the same directory, if the panel lists
-- one. Leave specific logos, other sports and signed URLs alone.
UPDATE channels
SET stream_icon = substr(stream_icon, 1, length(stream_icon) - length('offline.png')) || 'nhl.png'
WHERE upper(trim(name)) GLOB 'NHL [0-9]*'
  AND stream_icon GLOB 'https://*/offline.png'
  AND stream_icon NOT GLOB '*[?#@]*'
  AND stream_icon IN (
      SELECT substr(stream_icon, 1, length(stream_icon) - length('nhl.png')) || 'offline.png'
      FROM channels
      WHERE stream_icon GLOB 'https://*/nhl.png'
        AND is_adult = 0
  );
