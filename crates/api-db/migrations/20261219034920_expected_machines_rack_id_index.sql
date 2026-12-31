-- NVLink Domain members can be resolved through the expected machines of their racks.
CREATE INDEX idx_expected_machines_rack_id ON expected_machines (rack_id);
