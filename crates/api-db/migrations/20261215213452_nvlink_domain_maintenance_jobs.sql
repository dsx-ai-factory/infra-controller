-- Domain maintenance tracks one backend job per member rack, because backend
-- firmware and NVOS requests are rack-scoped.
ALTER TABLE nvlink_domains
    ADD COLUMN firmware_upgrade_jobs jsonb,
    ADD COLUMN nvos_update_jobs jsonb;
