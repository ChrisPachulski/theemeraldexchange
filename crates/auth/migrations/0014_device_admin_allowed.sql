-- 0014_device_admin_allowed.sql: whether a device may act as an admin.
--
-- The role is looked up from the member on every request, so a device's own
-- limit has to be stored beside its token. Devices signed in before this, or
-- by the member's own provider sign-in, keep the member's role (1). A device
-- linked by a code gets admin only when an admin ticks it at approval (0).
ALTER TABLE device_tokens ADD COLUMN admin_allowed INTEGER NOT NULL DEFAULT 1;
ALTER TABLE device_link_codes ADD COLUMN admin_allowed INTEGER NOT NULL DEFAULT 0;
