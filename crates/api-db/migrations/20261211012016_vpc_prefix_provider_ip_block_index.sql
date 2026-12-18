-- no-transaction
CREATE INDEX CONCURRENTLY network_vpc_prefixes_provider_ip_block ON network_vpc_prefixes (provider_ip_block_id)
    WHERE provider_ip_block_id IS NOT NULL;
