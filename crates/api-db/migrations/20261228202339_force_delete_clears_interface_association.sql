-- Force-delete keeps the interface rows of the machine unless asked to delete
-- them. Clearing machine_id there must also clear association_type, or the row
-- still claims a machine owner and is skipped by updates that need an
-- unowned interface.
CREATE OR REPLACE PROCEDURE public.cleanup_machine_by_id(IN deletion_machine_id character varying)
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE machine_interfaces
        SET machine_id = NULL,
            association_type = CASE
                WHEN association_type = 'Machine'::association_type THEN 'None'::association_type
                ELSE association_type
            END
        WHERE machine_id = deletion_machine_id;
    UPDATE machine_interfaces SET attached_dpu_machine_id = NULL WHERE attached_dpu_machine_id = deletion_machine_id;
    DELETE FROM measurement_journal WHERE report_id IN (SELECT report_id FROM measurement_reports WHERE machine_id = deletion_machine_id);
    DELETE FROM measurement_reports_values WHERE report_id IN (SELECT report_id FROM measurement_reports WHERE machine_id = deletion_machine_id);
    DELETE FROM measurement_reports WHERE machine_id = deletion_machine_id;
    DELETE FROM measurement_approved_machines WHERE machine_id = deletion_machine_id;
    DELETE FROM machine_topologies WHERE machine_id = deletion_machine_id;
    DELETE FROM machine_validation WHERE machine_id = deletion_machine_id;
    DELETE FROM dpa_interfaces WHERE machine_id = deletion_machine_id;
    DELETE FROM applied_dpu_remediations WHERE dpu_machine_id = deletion_machine_id;
    DELETE FROM machines WHERE id = deletion_machine_id;
END
$$;

-- Rows earlier force-deletes left behind. Every write that sets 'Machine' sets
-- machine_id with it, so a 'Machine' row with no owner is such a leftover.
UPDATE machine_interfaces
    SET association_type = 'None'::association_type
    WHERE association_type = 'Machine'::association_type
      AND machine_id IS NULL
      AND power_shelf_id IS NULL
      AND switch_id IS NULL;
