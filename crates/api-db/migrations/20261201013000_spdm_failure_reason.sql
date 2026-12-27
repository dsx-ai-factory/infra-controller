-- The typed reason of a failed attestation, kept out of `state` so older readers still parse it.
ALTER TABLE spdm_machine_devices_attestation ADD COLUMN failure_reason TEXT;
