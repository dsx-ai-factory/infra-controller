-- Each machine's last attestation event message. Keyed by when the machine was
-- created, with no reference to `machines`, so a removed machine's last message
-- outlives its row. `published_revision` is the last revision sent to the event
-- bus, `NULL` before the first.
CREATE TABLE attestation_last_messages (
    machine_id VARCHAR(64) NOT NULL,
    machine_created_at TIMESTAMPTZ NOT NULL,
    revision BIGINT NOT NULL,
    published_revision BIGINT,
    message JSONB NOT NULL,
    PRIMARY KEY (machine_id, machine_created_at)
);
