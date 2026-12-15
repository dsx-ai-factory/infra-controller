CREATE TYPE provider_ip_constraint_type AS ENUM ('reserved', 'on_demand', 'preemptible');

ALTER TABLE provider_ip_blocks ADD COLUMN constraint_type provider_ip_constraint_type
    CHECK (constraint_type IS NULL OR parent_id IS NOT NULL);
