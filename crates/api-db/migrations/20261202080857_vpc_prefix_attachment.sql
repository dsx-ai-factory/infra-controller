-- VpcPrefix attachment mode for FNN mix-mode: L3 (per-IF linknet, default) or
-- L2 (one stretchable VLAN/L2VNI segment created at prefix create for shared VFs).
ALTER TABLE network_vpc_prefixes
    ADD COLUMN attachment text NOT NULL DEFAULT 'L3';

ALTER TABLE network_vpc_prefixes
    ADD CONSTRAINT network_vpc_prefixes_attachment_check
    CHECK (attachment IN ('L3', 'L2'));

-- Populated in the same create transaction after the stretchable segment is saved.
ALTER TABLE network_vpc_prefixes
    ADD COLUMN l2_network_segment_id uuid;

ALTER TABLE network_vpc_prefixes
    ADD CONSTRAINT network_vpc_prefixes_l2_network_segment_id_fkey
    FOREIGN KEY (l2_network_segment_id)
    REFERENCES network_segments (id)
    ON DELETE RESTRICT;
