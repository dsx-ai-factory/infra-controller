-- Match the REST DPU extension service name limit.
ALTER TABLE extension_services
    ALTER COLUMN name TYPE VARCHAR(256);
