-- Match the REST operating system name limit.
ALTER TABLE os_images
    ALTER COLUMN name TYPE VARCHAR(256);
