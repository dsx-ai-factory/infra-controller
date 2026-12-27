-- Domain IDs become strings. A Domain that Core manages for a rack group is
-- identified by the rack group ID; other Domains keep their existing ID text.
ALTER TABLE nvlink_domain_members
    DROP CONSTRAINT expected_nvlink_domain_members_domain_id_fkey,
    DROP CONSTRAINT nvlink_domain_members_domain_id_rack_group_id_fkey,
    ALTER COLUMN domain_id TYPE varchar(128) USING domain_id::text;
ALTER TABLE nvlink_domains ALTER COLUMN id TYPE varchar(128) USING id::text;

UPDATE nvlink_domain_state_history h
SET object_id = d.rack_group_id
FROM nvlink_domains d
WHERE d.config->>'managed' = 'true' AND h.object_id = d.id;

UPDATE nvlink_domain_controller_queued_objects q
SET object_id = d.rack_group_id
FROM nvlink_domains d
WHERE d.config->>'managed' = 'true' AND q.object_id = d.id;

UPDATE nvlink_domain_members m
SET domain_id = d.rack_group_id
FROM nvlink_domains d
WHERE d.config->>'managed' = 'true' AND m.domain_id = d.id;

UPDATE nvlink_domains SET id = rack_group_id WHERE config->>'managed' = 'true';

ALTER TABLE nvlink_domain_members
    ADD FOREIGN KEY (domain_id, rack_group_id)
        REFERENCES nvlink_domains (id, rack_group_id) ON DELETE CASCADE;
