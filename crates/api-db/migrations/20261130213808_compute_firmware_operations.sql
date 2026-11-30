-- Keep compute firmware results attributable after rack maintenance is cleared.
CREATE TABLE compute_firmware_operations (
    operation_id uuid NOT NULL,
    machine_id varchar(64) NOT NULL REFERENCES machines(id) ON DELETE CASCADE ON UPDATE CASCADE,
    request_hash text NOT NULL,
    state jsonb NOT NULL,
    backend_job_id text,
    dispatch_started boolean NOT NULL DEFAULT false,
    rack_id varchar(64) NOT NULL,
    is_latest boolean NOT NULL DEFAULT true,
    error text,
    PRIMARY KEY (operation_id, machine_id)
);
CREATE UNIQUE INDEX compute_firmware_operations_current ON compute_firmware_operations (machine_id) WHERE is_latest;
