ALTER TABLE machine_interface_addresses
    ADD COLUMN duid_segment_id uuid REFERENCES network_segments(id),
    ADD COLUMN duid bytea,
    ADD COLUMN iaid bigint,
    ADD COLUMN duid_expires_at timestamptz,
    DROP CONSTRAINT machine_interface_addresses_owner_check,
    ADD CONSTRAINT machine_interface_addresses_owner_check CHECK (
        ((interface_id IS NOT NULL OR reserved_by_mac IS NOT NULL) AND
         num_nonnulls(duid_segment_id, duid, iaid, duid_expires_at) = 0)
        OR
        (interface_id IS NULL AND reserved_by_mac IS NULL AND
         num_nonnulls(duid_segment_id, duid, iaid, duid_expires_at) = 4 AND
         family(address) = 6 AND allocation_type = 'dhcp' AND
         octet_length(duid) BETWEEN 3 AND 130 AND iaid BETWEEN 0 AND 4294967295)
    );

CREATE UNIQUE INDEX machine_interface_addresses_duid_owner
    ON machine_interface_addresses (duid_segment_id, duid, iaid)
    WHERE duid_segment_id IS NOT NULL;

CREATE INDEX machine_interface_addresses_duid_expiry
    ON machine_interface_addresses (duid_expires_at)
    WHERE duid_expires_at IS NOT NULL;
