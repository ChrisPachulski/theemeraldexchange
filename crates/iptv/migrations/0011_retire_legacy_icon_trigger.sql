-- Older installations may correct NHL placeholder artwork when last_sync
-- changes. CatalogSync now does this inside the catalog transaction itself.
DROP TRIGGER IF EXISTS nhl_event_icons_after_legacy_sync;
