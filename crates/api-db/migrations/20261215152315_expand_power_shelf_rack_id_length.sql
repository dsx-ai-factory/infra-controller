-- Match expected_power_shelves.rack_id, which Power Shelf discovery copies here.
-- Widened in its own migration for lock order.
-- Sessions with cached queries returning this column need to reconnect after this change.
ALTER TABLE power_shelves ALTER COLUMN rack_id TYPE varchar(128);
