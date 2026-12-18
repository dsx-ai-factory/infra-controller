-- no-transaction
CREATE INDEX CONCURRENTLY network_prefixes_provider_ip_block ON network_prefixes (provider_ip_block_id)
    WHERE provider_ip_block_id IS NOT NULL;
