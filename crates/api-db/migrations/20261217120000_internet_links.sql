-- Internet links. The DPU of an instance translates that instance's public
-- IPs itself, on a VLAN sub-interface of its uplink toward the leaf. A DPU has
-- one link per VPC in which its instance has a public IP. Each link takes a
-- VLAN from the site's list and a /31 from the site's link pool, with the leaf
-- on the even address and the DPU on the odd one.

CREATE TABLE internet_links (
    dpu_machine_id varchar(64) NOT NULL,
    vpc_id uuid NOT NULL REFERENCES vpcs(id) ON DELETE CASCADE,
    -- The instance whose public IPs the link carries. No FK, like
    -- public_ips.target_instance_id. Deleting the instance releases the link.
    instance_id uuid NOT NULL,
    vlan_id integer NOT NULL CHECK (vlan_id BETWEEN 1 AND 4094),
    link_prefix cidr NOT NULL
        CHECK (family(link_prefix) = 4 AND masklen(link_prefix) = 31),
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    PRIMARY KEY (dpu_machine_id, vpc_id),
    -- One sub-interface per VLAN on a DPU, and one /31 per link at the site.
    CONSTRAINT internet_links_dpu_vlan_unique UNIQUE (dpu_machine_id, vlan_id),
    CONSTRAINT internet_links_link_prefix_unique UNIQUE (link_prefix)
);

CREATE INDEX internet_links_instance_key ON internet_links (instance_id);
CREATE INDEX internet_links_vpc_key ON internet_links (vpc_id);
