-- The reservation start identifies which DPF window still needs its first NIC admission.
-- The Scout sample's own poll time distinguishes it from a heartbeat written by older Core.
ALTER TABLE machines
    ADD COLUMN nic_firmware_first_write_window timestamptz,
    ADD COLUMN nic_firmware_scout jsonb;
