-- Tenant opt-in: size each physical partition's multicast groups limit by its GPU count.
ALTER TABLE nvlink_logical_partitions
    ADD COLUMN scale_multicast_with_gpu_count BOOLEAN NOT NULL DEFAULT false;

-- The multicast groups limit a physical partition was created with. NULL for rows
-- created before this column existed.
ALTER TABLE nvlink_partitions
    ADD COLUMN multicast_groups_limit INTEGER;
