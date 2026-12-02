-- Each machine's last attestation event message. Keyed by when the machine was
-- created, with no reference to `machines`, so a removed machine's last message
-- outlives its row.
CREATE TABLE attestation_last_messages (
    machine_id VARCHAR(64) NOT NULL,
    machine_created_at TIMESTAMPTZ NOT NULL,
    revision BIGINT NOT NULL,
    message JSONB NOT NULL,
    PRIMARY KEY (machine_id, machine_created_at)
);
