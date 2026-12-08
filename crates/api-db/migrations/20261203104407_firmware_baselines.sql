-- SOT manifests that say which firmware devices should run, kept as submitted.
-- The ID is {product}_{milestone}.
CREATE TABLE firmware_baselines (
    id text PRIMARY KEY,
    content_sha256 text NOT NULL,
    product text NOT NULL,
    milestone text NOT NULL,
    manifest text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TYPE rack_capability_type AS ENUM (
    'compute',
    'switch',
    'power_shelf'
);

-- The baseline each device type in a scope should run. A scope is a rack
-- profile, a vendor and model for machines outside racks, a rack, or one device.
CREATE TABLE firmware_baseline_assignments (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    rack_profile_id varchar(256),
    vendor text,
    model text,
    rack_id varchar(64),
    device_id varchar(64),
    device_type rack_capability_type NOT NULL,
    baseline_id text NOT NULL REFERENCES firmware_baselines (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT firmware_baseline_assignments_one_scope CHECK (
        num_nonnulls(rack_profile_id, vendor, rack_id, device_id) = 1
        AND (vendor IS NULL) = (model IS NULL)
    )
);

CREATE UNIQUE INDEX firmware_baseline_assignments_rack_profile_idx
    ON firmware_baseline_assignments (rack_profile_id, device_type);

CREATE UNIQUE INDEX firmware_baseline_assignments_vendor_model_idx
    ON firmware_baseline_assignments (vendor, lower(model), device_type);

CREATE UNIQUE INDEX firmware_baseline_assignments_rack_idx
    ON firmware_baseline_assignments (rack_id, device_type);

CREATE UNIQUE INDEX firmware_baseline_assignments_device_idx
    ON firmware_baseline_assignments (device_id, device_type);
