-- no-transaction
-- Give the health-history dedup lookup and retention trigger ordered access
-- to one machine's newest records without blocking live history writes.
CREATE INDEX CONCURRENTLY idx_machine_health_history_object_id_id
    ON machine_health_history (object_id, id);
