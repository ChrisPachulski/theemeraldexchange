-- 0013_device_link_network.sql: the network a link code was asked for from.
--
-- The client's IPv4 address or IPv6 /64, known only behind a trusted proxy
-- (NULL otherwise). Approving a code from another network, or an unknown one,
-- takes typing the code off the device's screen instead of one tap.
ALTER TABLE device_link_codes ADD COLUMN network TEXT;
