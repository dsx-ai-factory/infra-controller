-- Match expected_machines.rack_id, widened in its own migration for lock order.
-- Sessions with cached queries returning this column need to reconnect after this change.
ALTER TABLE machines ALTER COLUMN rack_id TYPE varchar(128);
