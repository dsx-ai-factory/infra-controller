// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Provider address space and the grants that fund tenant networking resources.

use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::site_prefix::SitePrefixId;
use carbide_uuid::vpc::VpcPrefixId;
use ipnetwork::IpNetwork;
use uuid::Uuid;

/// Routing class of a provider source, inherited by grants at every depth.
#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "provider_ip_routing_type", rename_all = "snake_case")]
pub enum ProviderIpRoutingType {
    /// Address space routed within the datacenter.
    DatacenterOnly,
    /// Address space designated for public routing.
    Public,
}

/// Classification of an IP Allocation Constraint in REST.
#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "provider_ip_constraint_type", rename_all = "snake_case")]
pub enum ProviderIpConstraintType {
    /// Reserved capacity.
    Reserved,
    /// On-demand capacity.
    OnDemand,
    /// Preemptible capacity.
    Preemptible,
}

/// A persisted provider source or tenant grant, with its root resolved for admission.
#[derive(Debug, sqlx::FromRow)]
pub struct ProviderIpBlock {
    /// Stable IP Block identity shared with REST inventory.
    pub id: Uuid,
    /// Canonical CIDR reserved by this block.
    pub prefix: IpNetwork,
    /// Grant CIDR at first creation or import. Resize only updates `prefix`.
    pub initial_prefix: Option<IpNetwork>,
    /// Original create selector. REST imports know the CIDR but not how it was selected.
    pub selected_by_length: Option<bool>,
    /// Routing class inherited from the root source.
    pub routing_type: ProviderIpRoutingType,
    /// Operator SitePrefix linked directly to this source, when present.
    pub site_prefix_id: Option<SitePrefixId>,
    /// Immediate source of a grant, absent for provider roots.
    pub parent_id: Option<Uuid>,
    /// CIDR of the top-level source that supplied this block.
    pub root_prefix: IpNetwork,
    /// Operator SitePrefix of the top-level source, when linked.
    pub root_site_prefix_id: Option<SitePrefixId>,
    /// Tenant that received the grant, absent for sources.
    pub tenant_organization_id: Option<String>,
    /// Allocation that issued the grant, absent for sources.
    pub allocation_id: Option<Uuid>,
    /// IP constraint that issued this grant within the Allocation.
    pub allocation_constraint_id: Option<Uuid>,
    /// Absent on sources and grants from clients that omitted the type.
    pub constraint_type: Option<ProviderIpConstraintType>,
}

/// Requested method of choosing a CIDR inside a parent block.
#[derive(Clone, Copy, Debug)]
pub enum PrefixSelection {
    /// Select a free, aligned CIDR of this prefix length.
    Length(u8),
    /// Use this canonical CIDR within the parent.
    Exact(IpNetwork),
}

/// One IP constraint in an Allocation request.
#[derive(Debug)]
pub struct GrantRequest {
    /// Stable identity of the resulting tenant IP Block.
    pub id: Uuid,
    /// Provider root or prior tenant grant supplying this space.
    pub source_id: Uuid,
    /// Stable identity of the Allocation constraint.
    pub constraint_id: Uuid,
    /// Classification supplied by the caller, when known.
    pub constraint_type: Option<ProviderIpConstraintType>,
    /// CIDR or prefix length requested from the source.
    pub selection: PrefixSelection,
    /// Existing REST-funded Subnets to associate during import.
    pub existing_subnet_ids: Vec<NetworkSegmentId>,
    /// Existing REST-funded VPC Prefixes to associate during import.
    pub existing_vpc_prefix_ids: Vec<VpcPrefixId>,
}

/// Complete IP grants requested together for a tenant Allocation.
pub struct AllocationRequest {
    /// Stable identity used to replay the Allocation.
    pub id: Uuid,
    /// Organization ID that receives every grant in the request.
    pub tenant: String,
    /// One requested grant for each distinct source.
    pub grants: Vec<GrantRequest>,
}

/// Stable identity and routing of a provider source to register or recover.
pub struct SourceRegistration {
    /// Provider IP Block identity shared with REST.
    pub id: Uuid,
    /// Canonical CIDR of the root.
    pub prefix: IpNetwork,
    /// Routing class inherited by grants.
    pub routing_type: ProviderIpRoutingType,
    /// Matching operator SitePrefix, absent for manual sources.
    pub site_prefix_id: Option<SitePrefixId>,
}
