-- Keep each explored endpoint's preingestion state transitions. object_id is
-- the BMC address without a netmask, as host(explored_endpoints.address).
CREATE TABLE preingestion_state_history (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    object_id text NOT NULL,
    state jsonb NOT NULL,
    state_version varchar(64) NOT NULL,
    "timestamp" timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX preingestion_state_history_object_id_idx
    ON preingestion_state_history (object_id);

CREATE FUNCTION preingestion_state_history_keep_limit() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- Writers for one endpoint share this lock so two inserts cannot both trim
    -- from the same 250-row window.
    PERFORM pg_advisory_xact_lock(hashtextextended(NEW.object_id, TG_RELID::bigint));
    DELETE FROM preingestion_state_history
    WHERE object_id = NEW.object_id
      AND id NOT IN (
          SELECT id
          FROM preingestion_state_history
          WHERE object_id = NEW.object_id
          ORDER BY id DESC
          LIMIT 250
      );
    RETURN NULL;
END;
$$;

CREATE TRIGGER t_preingestion_state_history_keep_limit
    AFTER INSERT ON preingestion_state_history
    FOR EACH ROW
    EXECUTE FUNCTION preingestion_state_history_keep_limit();
