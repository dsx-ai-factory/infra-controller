-- Tenant public IP reservations. Each row reserves one externally routable host
-- address on a VPC and, once attached to one private address of an instance,
-- carries a 1:1 translation to it.
-- Core owns the object; the datapath that realizes it is provided by the
-- configured network backend.

CREATE TYPE public_ip_state AS ENUM (
    'pending',
    'ready',
    'error'
);

CREATE TABLE public_ips (
    id uuid PRIMARY KEY,
    vpc_id uuid NOT NULL REFERENCES vpcs(id) ON DELETE CASCADE,
    address inet NOT NULL,
    -- The attached instance and the private address it holds in this VPC,
    -- validated by Core. No FK, so a public IP can be reserved before, and
    -- outlive, any particular instance.
    target_instance_id uuid,
    target_private_address inet,
    state public_ip_state NOT NULL,
    name varchar(256) NOT NULL,
    description varchar(1024) NOT NULL DEFAULT '',
    labels jsonb NOT NULL DEFAULT '{}',
    version varchar(64) NOT NULL,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    updated_at timestamp with time zone NOT NULL DEFAULT now(),
    -- A public address is assigned to at most one reservation at a time.
    CONSTRAINT public_ips_address_unique UNIQUE (address),
    CONSTRAINT public_ips_target_complete
        CHECK ((target_instance_id IS NULL) = (target_private_address IS NULL))
);

CREATE INDEX public_ips_vpc_key ON public_ips (vpc_id, id);
CREATE INDEX public_ips_target_instance_key
    ON public_ips (target_instance_id)
    WHERE target_instance_id IS NOT NULL;

-- A private address receives at most one public IP.
CREATE UNIQUE INDEX public_ips_target_private_address_unique
    ON public_ips (vpc_id, target_private_address)
    WHERE target_private_address IS NOT NULL;
