-- An admin's standing waiver of the machine's attestation failures: all three set, or none.
ALTER TABLE machines
    ADD COLUMN attestation_standing_waiver_set_by TEXT,
    ADD COLUMN attestation_standing_waiver_set_at TIMESTAMPTZ,
    ADD COLUMN attestation_standing_waiver_reason TEXT,
    ADD CONSTRAINT machines_attestation_standing_waiver_complete CHECK (
        (attestation_standing_waiver_set_by IS NULL) = (attestation_standing_waiver_set_at IS NULL)
        AND (attestation_standing_waiver_set_at IS NULL) = (attestation_standing_waiver_reason IS NULL)
    );
