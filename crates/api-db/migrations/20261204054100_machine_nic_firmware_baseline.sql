-- Keep verified NIC firmware, pending lockdown evidence and possible writes on the machine row.
ALTER TABLE machines ADD COLUMN nic_firmware_baseline jsonb;
