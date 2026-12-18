-- Keep provider inventory and reservation history independent of Core's schema.
-- Bounded hash keys avoid B-tree limits on opaque wire identities. Exact inputs
-- remain in the stored messages and are compared before replaying a result.
CREATE TABLE provider_pool (
    pool_key BYTEA PRIMARY KEY CHECK (octet_length(pool_key) = 32),
    authority_id TEXT NOT NULL,
    pool_id TEXT NOT NULL,
    value_domain INTEGER NOT NULL CHECK (value_domain IN (1, 2, 3)),
    inventory BYTEA[] NOT NULL
);

CREATE TABLE provider_definition (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY,
    binding_key BYTEA NOT NULL CHECK (octet_length(binding_key) = 32),
    revision_key BYTEA NOT NULL CHECK (octet_length(revision_key) = 32),
    pool_key BYTEA NOT NULL REFERENCES provider_pool(pool_key),
    request BYTEA NOT NULL,
    PRIMARY KEY (binding_key, revision_key)
);
CREATE INDEX provider_definition_latest ON provider_definition (binding_key, sequence DESC);

CREATE TABLE provider_operation (
    request_key BYTEA PRIMARY KEY CHECK (octet_length(request_key) = 32),
    -- A cancellation can arrive before the allocation method and inputs.
    method TEXT CHECK (method IN ('allocate', 'exact')),
    request BYTEA NOT NULL,
    result BYTEA NOT NULL,
    allocation_id TEXT UNIQUE
);

CREATE TABLE provider_reservation (
    pool_key BYTEA NOT NULL REFERENCES provider_pool(pool_key),
    value BYTEA NOT NULL,
    request_key BYTEA NOT NULL UNIQUE REFERENCES provider_operation(request_key),
    PRIMARY KEY (pool_key, value)
);
