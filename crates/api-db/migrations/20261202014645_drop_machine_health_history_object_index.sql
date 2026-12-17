-- no-transaction
-- The compound index covers object_id lookups. Remove the old index without
-- queuing live history reads and writes behind a waiting exclusive lock.
DROP INDEX CONCURRENTLY idx_machine_health_history_object_id;
