-- Tuners an admin removed. The device may well still answer on the network, so
-- it has to be remembered to be left alone; naming it again (HDHOMERUN_HOSTS or
-- the add route) takes it up again.
--
-- `slot` is the device's block of channel ids (0018): it is kept for the device
-- and never given to another one, since favourites and recordings hold the ids.
CREATE TABLE IF NOT EXISTS tuner_removed (
  device_id  TEXT    PRIMARY KEY,
  slot       INTEGER NOT NULL UNIQUE,
  removed_at TEXT    NOT NULL
);
