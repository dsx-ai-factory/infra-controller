-- Match expected_switches.rack_id, which Switch discovery copies here.
-- Widened in its own migration for lock order.
-- Sessions with cached queries returning this column need to reconnect after this change.
ALTER TABLE switches ALTER COLUMN rack_id TYPE varchar(128);
