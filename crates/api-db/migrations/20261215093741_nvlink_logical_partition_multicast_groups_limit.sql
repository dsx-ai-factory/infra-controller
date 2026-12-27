-- Admin-set multicast groups limits for a logical partition's physical partitions,
-- applied when each is created: by rack ID for hosts in a rack, by GPU chassis
-- serial for hosts without one. A rack or chassis absent from its map uses the
-- default limit.
ALTER TABLE nvlink_logical_partitions
    ADD COLUMN rack_multicast_groups_limits JSONB NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN chassis_serial_multicast_groups_limits JSONB NOT NULL DEFAULT '{}'::jsonb;
