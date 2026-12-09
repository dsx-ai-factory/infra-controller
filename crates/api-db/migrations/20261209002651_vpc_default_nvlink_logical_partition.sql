-- Persist the VPC's default NVLink logical partition so Site inventory can
-- reconstruct it when a create workflow times out after Core commits.
ALTER TABLE vpcs ADD COLUMN default_nvlink_logical_partition_id UUID;
