-- Core writers replace the whole firmware baseline. Track the request source
-- and timestamps across its pending, started, and withdrawn states.
ALTER TABLE machines
    ADD COLUMN nic_firmware_idle_requested_by machine_pending_action_actor,
    ADD COLUMN nic_firmware_idle_requested_at timestamptz,
    ADD COLUMN nic_firmware_idle_started_at timestamptz;

CREATE FUNCTION track_idle_nic_firmware_request() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.nic_firmware_baseline #>> '{idle_update,state}' = 'started' THEN
        NEW.nic_firmware_idle_started_at := clock_timestamp();
        NEW.nic_firmware_idle_requested_at := coalesce(
            OLD.nic_firmware_idle_requested_at,
            (OLD.nic_firmware_baseline #>> '{idle_update,preparation,requested_at}')::timestamptz);
    ELSIF OLD.nic_firmware_baseline #>> '{idle_update,state}' = 'started'
          AND NEW.nic_firmware_baseline #>> '{idle_update,state}' = 'pending' THEN
        NEW.nic_firmware_idle_started_at := NULL;
    ELSE
        NEW.nic_firmware_idle_requested_by := NULL;
        NEW.nic_firmware_idle_requested_at := NULL;
        NEW.nic_firmware_idle_started_at := NULL;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER track_idle_nic_firmware_request BEFORE UPDATE OF nic_firmware_baseline ON machines
    FOR EACH ROW WHEN (
        (OLD.nic_firmware_baseline #>> '{idle_update,state}', OLD.nic_firmware_baseline #>> '{idle_update,preparation,requested_at}')
        IS DISTINCT FROM
        (NEW.nic_firmware_baseline #>> '{idle_update,state}', NEW.nic_firmware_baseline #>> '{idle_update,preparation,requested_at}')
    )
    EXECUTE FUNCTION track_idle_nic_firmware_request();
