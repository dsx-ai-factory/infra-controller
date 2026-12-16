-- Match racks.id so a rack scope assignment can name any stored rack. Widened
-- in its own migration for lock order.
-- Sessions with cached queries returning this column need to reconnect after this change.
ALTER TABLE firmware_baseline_assignments ALTER COLUMN rack_id TYPE varchar(128);
