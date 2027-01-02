-- Public IPs, the internet links and GW slots that render them, and the holds on released
-- addresses. A site with no public pool, GW DPUs or [tray_internet] section writes none of them.

CREATE TYPE public_ip_state AS ENUM (
    'pending',
    'ready',
    'error',
    'deleting'
);

CREATE TABLE public_ips (
    id uuid PRIMARY KEY,
    vpc_id uuid NOT NULL REFERENCES vpcs(id),
    address inet NOT NULL,
    -- No foreign key: a public IP can outlive the instance it targets.
    target_instance_id uuid,
    release_with_instance boolean NOT NULL DEFAULT false,
    -- Only the controller writes state. Delete records the request here and the controller
    -- moves the public IP to deleting.
    state public_ip_state NOT NULL,
    controller_state_version varchar(64) NOT NULL DEFAULT 'V1-T1666644937952268',
    controller_state_outcome jsonb,
    deleted timestamp with time zone,
    name varchar(256) NOT NULL,
    description varchar(1024) NOT NULL DEFAULT '',
    labels jsonb NOT NULL DEFAULT '{}',
    version varchar(64) NOT NULL,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    updated_at timestamp with time zone NOT NULL DEFAULT now(),
    CONSTRAINT public_ips_host_address_check
        CHECK (masklen(address) = CASE family(address) WHEN 4 THEN 32 ELSE 128 END),
    CONSTRAINT public_ips_release_needs_target_check
        CHECK (NOT release_with_instance OR target_instance_id IS NOT NULL)
);

-- A deleted public IP keeps its row until its DPUs dropped the address. The address hold, not
-- these indexes, decides when the address can be taken again.
CREATE UNIQUE INDEX public_ips_address_key ON public_ips (address)
    WHERE deleted IS NULL;
CREATE UNIQUE INDEX public_ips_vpc_target_key ON public_ips (vpc_id, target_instance_id)
    WHERE target_instance_id IS NOT NULL AND deleted IS NULL;
CREATE INDEX public_ips_vpc_id_idx ON public_ips (vpc_id);
CREATE INDEX public_ips_target_instance_id_idx ON public_ips (target_instance_id)
    WHERE target_instance_id IS NOT NULL;

CREATE TABLE public_ips_controller_iteration_ids (
    id BIGSERIAL PRIMARY KEY,
    started_at TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE public_ips_controller_queued_objects (
    object_id TEXT PRIMARY KEY,
    processed_by TEXT,
    processing_started_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- What Core last sent a DPU about GW objects and the version the DPU last applied. The version
-- rises whenever the digest of the sent config changes, so no version is sent twice.
CREATE TABLE dpu_gw_configs (
    dpu_machine_id text PRIMARY KEY,
    version bigint NOT NULL CHECK (version > 0),
    digest text NOT NULL,
    applied_version bigint,
    reported_at timestamp with time zone,
    -- The operator recorded the DPU as powered off or cut off from its uplinks.
    fenced_at timestamp with time zone,
    updated_at timestamp with time zone NOT NULL DEFAULT now()
);

-- Other GW objects add their kinds with their own tables.
CREATE TYPE gw_object_kind AS ENUM (
    'public_ip'
);

CREATE TYPE gw_object_state AS ENUM (
    'pending',
    'ready',
    'error'
);

-- The DPU's last stored report, one row per object it renders. A new report replaces all rows of
-- the DPU.
CREATE TABLE gw_object_reports (
    dpu_machine_id text NOT NULL,
    kind gw_object_kind NOT NULL,
    object_id uuid NOT NULL,
    state gw_object_state NOT NULL,
    message text NOT NULL DEFAULT '',
    PRIMARY KEY (dpu_machine_id, kind, object_id)
);

CREATE INDEX gw_object_reports_object_idx ON gw_object_reports (kind, object_id);

-- A tray DPU's sub-interface toward the leaf's internet VRF, one per VPC of its instance that
-- needs one.
CREATE TABLE tray_internet_links (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    dpu_machine_id text NOT NULL,
    vpc_id uuid NOT NULL REFERENCES vpcs(id),
    -- No foreign key: deleting the instance releases its links.
    instance_id uuid NOT NULL,
    vlan_id integer NOT NULL CHECK (vlan_id BETWEEN 1 AND 4094),
    -- The leaf has the even address, the DPU the odd one.
    link_prefix cidr NOT NULL CHECK (family(link_prefix) = 4 AND masklen(link_prefix) = 31),
    egress_address inet
        CHECK (egress_address IS NULL OR (family(egress_address) = 4 AND masklen(egress_address) = 32)),
    -- Set on release. The VLAN and /31 stay taken until the DPU applied a later GW config.
    released_version bigint,
    created_at timestamp with time zone NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX tray_internet_links_dpu_vpc_key ON tray_internet_links (dpu_machine_id, vpc_id)
    WHERE released_version IS NULL;
CREATE UNIQUE INDEX tray_internet_links_dpu_vlan_key ON tray_internet_links (dpu_machine_id, vlan_id);
CREATE UNIQUE INDEX tray_internet_links_prefix_key ON tray_internet_links (link_prefix);
CREATE UNIQUE INDEX tray_internet_links_egress_key ON tray_internet_links (egress_address);
CREATE INDEX tray_internet_links_instance_id_idx ON tray_internet_links (instance_id);
CREATE INDEX tray_internet_links_vpc_id_idx ON tray_internet_links (vpc_id);

-- Interconnect slots come with interconnect attachments.
CREATE TYPE gw_slot_kind AS ENUM (
    'internet'
);

-- A slot listed under a [[gw_dpus]] entry, assigned to a VPC. The slot's addresses stay in
-- site configuration.
CREATE TABLE gw_slot_assignments (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    gw_dpu_machine_id text NOT NULL,
    kind gw_slot_kind NOT NULL,
    uplink text NOT NULL,
    vlan_id integer NOT NULL CHECK (vlan_id BETWEEN 1 AND 4094),
    -- The GW group the slot was taken in. A VPC's group is the one on its assignments.
    gw_group text NOT NULL,
    vpc_id uuid NOT NULL REFERENCES vpcs(id),
    -- The VLAN of the VPC's L3 VNI on this GW DPU. Every assignment of the VPC on the DPU has the
    -- same one, and no other VPC takes it while one of them remains.
    l3vni_vlan integer NOT NULL CHECK (l3vni_vlan BETWEEN 1 AND 4094),
    -- Set on release. The slot stays taken until the DPU applied a later GW config.
    released_version bigint,
    created_at timestamp with time zone NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX gw_slot_assignments_slot_key
    ON gw_slot_assignments (gw_dpu_machine_id, uplink, vlan_id);
CREATE UNIQUE INDEX gw_slot_assignments_internet_vpc_key
    ON gw_slot_assignments (gw_dpu_machine_id, vpc_id)
    WHERE kind = 'internet' AND released_version IS NULL;
CREATE INDEX gw_slot_assignments_vpc_id_idx ON gw_slot_assignments (vpc_id);

-- A released public address. Other VPCs cannot take it until every DPU on the hold applied a
-- GW config later than the one it had at the release, and the reuse delay passed.
CREATE TABLE public_address_holds (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    address inet NOT NULL,
    -- No foreign key: the hold outlives a VPC deleted during the reuse delay.
    vpc_id uuid NOT NULL,
    released_at timestamp with time zone NOT NULL DEFAULT now()
);

CREATE INDEX public_address_holds_address_idx ON public_address_holds (address);

CREATE TABLE public_address_hold_dpus (
    hold_id bigint NOT NULL REFERENCES public_address_holds(id) ON DELETE CASCADE,
    dpu_machine_id text NOT NULL,
    -- The DPU's GW config version at the release.
    released_version bigint NOT NULL,
    PRIMARY KEY (hold_id, dpu_machine_id)
);

CREATE INDEX public_address_hold_dpus_dpu_machine_id_idx
    ON public_address_hold_dpus (dpu_machine_id);
