-- Keep confirmed NIC firmware after the host leaves the update state.
ALTER TABLE machines ADD COLUMN nic_firmware_baseline jsonb;
