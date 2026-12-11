-- Provider sources and the tenant blocks granted from them share the REST IP Block identity.
-- Only a source can also be linked to an operator SitePrefix.
CREATE TYPE provider_ip_routing_type AS ENUM ('datacenter_only', 'public');

CREATE TABLE provider_ip_blocks (
    id uuid PRIMARY KEY,
    prefix cidr NOT NULL,
    site_prefix_id uuid UNIQUE REFERENCES site_prefixes(id) ON DELETE CASCADE,
    routing_type provider_ip_routing_type,
    parent_id uuid,
    parent_prefix cidr,
    tenant_organization_id text REFERENCES tenants(organization_id) ON DELETE RESTRICT,
    allocation_id uuid,
    allocation_constraint_id uuid UNIQUE,
    CHECK (
        (parent_id IS NULL AND routing_type IS NOT NULL AND num_nonnulls(tenant_organization_id, allocation_id, allocation_constraint_id) = 0)
        OR (parent_id IS NOT NULL AND site_prefix_id IS NULL AND routing_type IS NULL
            AND num_nonnulls(tenant_organization_id, allocation_id, allocation_constraint_id) = 3)
    ),
    UNIQUE (allocation_id, parent_id),
    CHECK (id <> parent_id),
    UNIQUE (id, prefix),
    FOREIGN KEY (parent_id, parent_prefix) REFERENCES provider_ip_blocks(id, prefix)
        MATCH FULL ON DELETE RESTRICT,
    CONSTRAINT provider_ip_blocks_within_parent CHECK (prefix <<= parent_prefix),
    CONSTRAINT provider_ip_blocks_root_overlap EXCLUDE USING gist (prefix inet_ops WITH &&)
        WHERE (parent_id IS NULL),
    CONSTRAINT provider_ip_blocks_sibling_overlap EXCLUDE USING gist (
        parent_id WITH =, prefix inet_ops WITH &&
    ) WHERE (parent_id IS NOT NULL)
);

ALTER TABLE network_vpc_prefixes ADD COLUMN provider_ip_block_id uuid
    REFERENCES provider_ip_blocks(id) ON DELETE RESTRICT;
ALTER TABLE network_prefixes ADD COLUMN provider_ip_block_id uuid
    REFERENCES provider_ip_blocks(id) ON DELETE RESTRICT;

CREATE INDEX network_vpc_prefixes_provider_ip_block ON network_vpc_prefixes (provider_ip_block_id)
    WHERE provider_ip_block_id IS NOT NULL;
CREATE INDEX network_prefixes_provider_ip_block ON network_prefixes (provider_ip_block_id)
    WHERE provider_ip_block_id IS NOT NULL;
