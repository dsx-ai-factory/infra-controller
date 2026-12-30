-- Track when an endpoint entered its preingestion state and what its last
-- handler run reported. Both stay NULL until preingestion records them; the
-- existing version column counts exploration report updates, not state changes.
ALTER TABLE explored_endpoints
    ADD COLUMN preingestion_state_version varchar(64),
    ADD COLUMN preingestion_state_outcome jsonb;
