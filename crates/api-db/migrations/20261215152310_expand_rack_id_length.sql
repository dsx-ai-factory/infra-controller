-- Match machines.rack_id. Altering either column rebuilds the cm_actions foreign
-- key, which locks both tables, so they widen together.
-- Sessions with cached queries returning these columns need to reconnect after this change.
ALTER TABLE racks ALTER COLUMN id TYPE varchar(128);
ALTER TABLE cm_actions ALTER COLUMN rack_id TYPE varchar(128);
