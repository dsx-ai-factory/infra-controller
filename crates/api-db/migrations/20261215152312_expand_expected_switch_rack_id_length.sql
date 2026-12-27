-- Match expected_racks.rack_id so a Switch member can name any expected rack.
-- Widened in its own migration for lock order.
-- Sessions with cached queries returning this column need to reconnect after this change.
ALTER TABLE expected_switches ALTER COLUMN rack_id TYPE varchar(128);
