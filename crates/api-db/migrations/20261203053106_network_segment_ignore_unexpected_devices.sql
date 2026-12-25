-- Existing and new segments keep handing dynamic DHCP addresses to every device.
-- Only underlay segments may restrict new addresses to expected devices.
ALTER TABLE network_segments
    ADD COLUMN ignore_unexpected_devices BOOLEAN NOT NULL DEFAULT false,
    ADD CONSTRAINT network_segments_ignore_unexpected_devices_check CHECK (
        NOT ignore_unexpected_devices OR network_segment_type = 'underlay'
    );
