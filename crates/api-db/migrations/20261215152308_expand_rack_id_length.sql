-- Match expected_racks.rack_id across expected-machine creation, discovery and
-- rack maintenance actions.
-- Sessions with cached queries returning these columns need to reconnect after this change.
ALTER TABLE expected_machines ALTER COLUMN rack_id TYPE varchar(128);
ALTER TABLE machines ALTER COLUMN rack_id TYPE varchar(128);
ALTER TABLE racks ALTER COLUMN id TYPE varchar(128);
ALTER TABLE cm_actions ALTER COLUMN rack_id TYPE varchar(128);
