-- Record when each Domain declaration was created and last changed.
ALTER TABLE nvlink_domains
    ADD COLUMN created timestamptz,
    ADD COLUMN updated timestamptz;

-- Only retained Created events establish when an existing declaration was created.
UPDATE nvlink_domains d
SET created = h.created
FROM (
    SELECT object_id, MIN(timestamp) AS created
    FROM nvlink_domain_state_history
    WHERE state = '{"state":"created"}'::jsonb
    GROUP BY object_id
) h
WHERE d.id::text = h.object_id;

-- Install defaults after the backfill so unknown historical times stay NULL.
ALTER TABLE nvlink_domains
    ALTER COLUMN created SET DEFAULT now(),
    ALTER COLUMN updated SET DEFAULT now();

CREATE FUNCTION set_nvlink_domain_updated() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.updated = now();
    RETURN NEW;
END;
$$;

CREATE TRIGGER trigger_update_nvlink_domains_timestamp
BEFORE UPDATE ON nvlink_domains FOR EACH ROW
EXECUTE FUNCTION set_nvlink_domain_updated();
