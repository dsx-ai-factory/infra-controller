-- Match expected_racks.rack_id. Each rack ID table widens in its own migration
-- so no migration holds one table while waiting for another, since running
-- API transactions take machines and expected_machines in either order.
-- Sessions with cached queries returning this column need to reconnect after this change.
ALTER TABLE expected_machines ALTER COLUMN rack_id TYPE varchar(128);
