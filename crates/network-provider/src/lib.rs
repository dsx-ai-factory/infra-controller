// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! NICo's side of the network provider contract, `network_provider.v1alpha1`.
//!
//! An External VPC names one external network provider for its whole life. NICo owns the VPC, its
//! segments and the endpoints attached to them, and decides their lifecycle. The provider realizes
//! them on its fabric, maps each endpoint to a switch port and allocates the addresses. NICo calls
//! a provider through [`NetworkProvider`], whose methods map one to one to the RPCs of the
//! contract.
//!
//! [`InMemoryNetworkProvider`] implements the contract without a fabric, for tests. With the
//! `test-support` feature, `conformance` checks any implementation against the contract.

use std::collections::BTreeSet;
use std::net::IpAddr;

use async_trait::async_trait;
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use tonic::Status;

#[cfg(any(test, feature = "test-support"))]
pub mod conformance;
mod in_memory;

pub use in_memory::{Action, CabledInterface, Change, InMemoryConfig, InMemoryNetworkProvider};

/// The calls NICo makes on a network provider, one per RPC of `network_provider.v1alpha1`, whose
/// protobuf documents the invariants every implementation keeps.
///
/// An implementation calls the provider as one client identity, the one it authenticates with, and
/// sees only the objects that identity created. Mutating calls take the object's generation and
/// the NICo request id, `<nico id>:<generation>`, that the provider records on its downstream
/// changes. A call older than one the provider already accepted for the object is refused with
/// [`NetworkProviderError::Aborted`], also after the object is deleted.
#[async_trait]
pub trait NetworkProvider: Send + Sync + std::fmt::Debug {
    /// Returns the contract version, the adapter identity and the declared capabilities.
    async fn get_capabilities(&self) -> Result<Capabilities, NetworkProviderError>;

    /// Creates the VPC or converges it to `vpc`, including its route imports.
    async fn ensure_vpc(
        &self,
        vpc: &VpcSpec,
        generation: u64,
        request_id: &str,
    ) -> Result<Vpc, NetworkProviderError>;

    /// Removes the VPC. Refused with [`NetworkProviderError::FailedPrecondition`] while it has
    /// segments. Deleting a VPC that does not exist succeeds.
    async fn delete_vpc(
        &self,
        vpc: &ObjectRef,
        generation: u64,
        request_id: &str,
    ) -> Result<(), NetworkProviderError>;

    /// Returns the VPC as realized, or `None` when the provider has no such VPC.
    async fn get_vpc(&self, vpc: &ObjectRef) -> Result<Option<Vpc>, NetworkProviderError>;

    /// Lists the VPCs a page at a time. `page_token` is the previous page's `next_page_token`, or
    /// `None` for the first page.
    async fn list_vpcs(&self, page_token: Option<&str>) -> Result<Page<Vpc>, NetworkProviderError>;

    /// Creates the segment or converges it to `segment`. The provider chooses the segment's
    /// prefixes, and a bridged segment's gateways, and reports them once the segment is realized.
    /// Only `dhcp_relay` and `service_prefixes` may change after creation. Any other change is
    /// refused with [`NetworkProviderError::Invalid`].
    async fn ensure_segment(
        &self,
        segment: &SegmentSpec,
        generation: u64,
        request_id: &str,
    ) -> Result<Segment, NetworkProviderError>;

    /// Removes the segment. Refused with [`NetworkProviderError::FailedPrecondition`] while an
    /// endpoint is attached to it. Deleting a segment that does not exist succeeds.
    async fn delete_segment(
        &self,
        segment: &ObjectRef,
        generation: u64,
        request_id: &str,
    ) -> Result<(), NetworkProviderError>;

    /// Returns the segment as realized, or `None` when the provider has no such segment.
    async fn get_segment(
        &self,
        segment: &ObjectRef,
    ) -> Result<Option<Segment>, NetworkProviderError>;

    /// Lists the segments, or only those of the VPC `nico_vpc_id`, a page at a time.
    async fn list_segments(
        &self,
        nico_vpc_id: Option<&str>,
        page_token: Option<&str>,
    ) -> Result<Page<Segment>, NetworkProviderError>;

    /// Converges the endpoint's attachments to `endpoint` and returns the allocations of each. An
    /// empty attachment list isolates the endpoint and is never refused.
    async fn ensure_endpoint(
        &self,
        endpoint: &EndpointSpec,
        generation: u64,
        request_id: &str,
    ) -> Result<Endpoint, NetworkProviderError>;

    /// Isolates the endpoint, releases its allocations and forgets it, apart from its generation.
    /// Deleting an endpoint that does not exist succeeds.
    async fn delete_endpoint(
        &self,
        endpoint: &ObjectRef,
        generation: u64,
        request_id: &str,
    ) -> Result<(), NetworkProviderError>;

    /// Returns the endpoint as realized, or `None` when the provider has no such endpoint.
    async fn get_endpoint(
        &self,
        endpoint: &ObjectRef,
    ) -> Result<Option<Endpoint>, NetworkProviderError>;

    /// Lists the endpoints, or only those attached to the segment `nico_segment_id`, a page at a
    /// time.
    async fn list_endpoints(
        &self,
        nico_segment_id: Option<&str>,
        page_token: Option<&str>,
    ) -> Result<Page<Endpoint>, NetworkProviderError>;
}

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    /// The objects on the page.
    pub items: Vec<T>,
    /// Passed back to get the next page, or `None` on the last one.
    pub next_page_token: Option<String>,
}

/// A failed provider call, by the status code the contract gives it.
#[derive(Debug, thiserror::Error)]
pub enum NetworkProviderError {
    /// The call needs a capability the provider does not declare (`UNIMPLEMENTED`).
    #[error("not supported by the provider: {0}")]
    Unsupported(String),
    /// An object the call refers to, such as the VPC of a segment, does not exist (`NOT_FOUND`).
    #[error("not found: {0}")]
    NotFound(String),
    /// The provider cannot map the endpoint to its fabric, or the object to delete still has
    /// children (`FAILED_PRECONDITION`).
    #[error("failed precondition: {0}")]
    FailedPrecondition(String),
    /// The intent is malformed or changes a fixed field (`INVALID_ARGUMENT`).
    #[error("invalid intent: {0}")]
    Invalid(String),
    /// The call's generation is older than one the provider already accepted for the object
    /// (`ABORTED`). NICo drops the call, since something newer is in place.
    #[error("superseded: {0}")]
    Aborted(String),
    /// NICo's identity is not allowed (`PERMISSION_DENIED`).
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// The provider has no prefix, address or tag left for the request (`RESOURCE_EXHAUSTED`).
    /// Retryable.
    #[error("provider exhausted: {0}")]
    Exhausted(String),
    /// The controller or agent failed (`UNAVAILABLE`). Retryable.
    #[error("provider unavailable: {0}")]
    Unavailable(String),
}

impl From<NetworkProviderError> for Status {
    fn from(error: NetworkProviderError) -> Self {
        match error {
            NetworkProviderError::Unsupported(message) => Self::unimplemented(message),
            NetworkProviderError::NotFound(message) => Self::not_found(message),
            NetworkProviderError::FailedPrecondition(message) => Self::failed_precondition(message),
            NetworkProviderError::Invalid(message) => Self::invalid_argument(message),
            NetworkProviderError::Aborted(message) => Self::aborted(message),
            NetworkProviderError::PermissionDenied(message) => Self::permission_denied(message),
            NetworkProviderError::Exhausted(message) => Self::resource_exhausted(message),
            NetworkProviderError::Unavailable(message) => Self::unavailable(message),
        }
    }
}

/// What a provider declares it supports. A call that needs anything else is refused with
/// [`NetworkProviderError::Unsupported`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Semantic version of the contract the provider implements. NICo won't talk to a provider on
    /// a different major version.
    pub contract_version: String,
    /// Adapter identity, for status pages and logs.
    pub adapter: String,
    /// Allocates IPv4 addresses.
    pub ipv4: bool,
    /// Allocates IPv6 addresses.
    pub ipv6: bool,
    /// Realizes [`SegmentMode::Bridged`] segments.
    pub bridged_segments: bool,
    /// Realizes [`SegmentMode::Routed`] segments.
    pub routed_segments: bool,
    /// An endpoint may carry more than one attachment, each with its own 802.1q tag.
    pub tagged_attachments: bool,
    /// An attachment may ask for a delegated prefix.
    pub delegated_prefixes: bool,
    /// Two VPCs of the provider may use overlapping addresses.
    pub overlapping_addresses: bool,
    /// Supports [`VpcSpec::import_from`].
    pub peering: bool,
    /// Relays DHCP from a segment to the servers in [`SegmentSpec::dhcp_relay`].
    pub dhcp_relay: bool,
}

/// Names an object on Delete and Get calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRef {
    /// NICo's id of the object.
    pub nico_id: String,
    /// The provider's handle from the Ensure call, when NICo has it.
    pub handle: Option<String>,
}

/// How far an object is realized on the fabric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Recorded, not realized yet.
    Pending,
    /// Realized on the fabric.
    Ready,
    /// The provider gave up on realizing it. [`ObjectStatus::message`] says why.
    Error,
}

/// The realized state of an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectStatus {
    /// How far the object is realized.
    pub state: State,
    /// The generation of the spec last realized on the fabric, or 0 before the first one is. With
    /// [`State::Ready`], every field of that spec is realized.
    pub observed_generation: u64,
    /// For operators. NICo shows it without interpreting it.
    pub message: String,
}

/// A tenant VPC as NICo intends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpcSpec {
    /// NICo's id of the VPC.
    pub nico_vpc_id: String,
    /// The owning tenant organization, for the provider's naming and audit.
    pub tenant: String,
    /// The VPC's name in NICo, for the provider's naming. Not a key: two VPCs can have the same
    /// tenant and name.
    pub name: String,
    /// NICo ids of VPCs of this provider whose routes this VPC receives. Ensuring the VPC
    /// converges route import to exactly this set. Needs `peering` when not empty.
    pub import_from: BTreeSet<String>,
}

/// A VPC as the provider reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vpc {
    /// NICo's id of the VPC.
    pub nico_vpc_id: String,
    /// The provider's handle.
    pub handle: String,
    /// How far the VPC is realized.
    pub status: ObjectStatus,
}

/// How a segment connects its endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentMode {
    /// One broadcast domain with a gateway. Needs `bridged_segments`.
    Bridged,
    /// Each attachment gets a point-to-point link of its own, a /31 for IPv4 or a /127 for IPv6,
    /// with the gateway on the lower address and the host on the upper one. That's how FNN
    /// connects a host behind a DPU, so a host looks the same with or without one. Needs
    /// `routed_segments`.
    Routed,
}

/// A segment of an External VPC as NICo intends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSpec {
    /// NICo's id of the segment.
    pub nico_segment_id: String,
    /// NICo's id of the VPC the segment belongs to.
    pub nico_vpc_id: String,
    /// How the segment connects its endpoints.
    pub mode: SegmentMode,
    /// Allocate an IPv4 prefix. A segment allocates at least one family, and only declared ones.
    pub ipv4: bool,
    /// Allocate an IPv6 prefix.
    pub ipv6: bool,
    /// Length of the IPv4 prefix the tenant asked for, or `None` to let the provider choose.
    pub ipv4_prefix_length: Option<u8>,
    /// Length of the IPv6 prefix the tenant asked for, or `None` to let the provider choose.
    pub ipv6_prefix_length: Option<u8>,
    /// DHCP servers the segment's gateway relays to. Needs `dhcp_relay` when not empty.
    pub dhcp_relay: Vec<IpAddr>,
    /// Prefixes hosts on the segment must reach outside the VPC, such as NICo's boot and
    /// metadata services.
    pub service_prefixes: Vec<IpNetwork>,
}

/// A prefix the provider assigned to a segment: a bridged segment's subnet, or the pool a routed
/// segment carves its links from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentPrefix {
    /// The prefix.
    pub prefix: IpNetwork,
    /// The gateway address inside `prefix` of a bridged segment. `None` on a routed segment,
    /// where each link has its own.
    pub gateway: Option<IpAddr>,
}

/// A segment as the provider reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// NICo's id of the segment.
    pub nico_segment_id: String,
    /// NICo's id of the segment's VPC.
    pub nico_vpc_id: String,
    /// The provider's handle.
    pub handle: String,
    /// How far the segment is realized.
    pub status: ObjectStatus,
    /// One per allocated family, set once the segment is realized.
    pub prefixes: Vec<SegmentPrefix>,
}

/// The host an endpoint belongs to, by identifiers NICo and the provider agree on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRef {
    /// NICo's id of the machine.
    pub nico_machine_id: String,
    /// The machine's serial number.
    pub serial_number: String,
}

/// One logical network interface of a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceRef {
    /// The interface's name in NICo's host inventory, stable across reboots and reinstalls.
    pub name: String,
    /// The physical interface identifier, the one cabling records use, when the host inventory
    /// declares one.
    pub physical_name: Option<String>,
    /// The interface's MAC address.
    pub mac_address: MacAddress,
}

/// One segment an endpoint is attached to. Changing `tagged` or a delegated prefix length
/// replaces the attachment, as if it were removed and added in one call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachmentSpec {
    /// NICo's id of the segment.
    pub nico_segment_id: String,
    /// Carry the segment with the 802.1q tag the provider returns. At most one attachment per
    /// endpoint is untagged. Needs `tagged_attachments`.
    pub tagged: bool,
    /// Ask for a delegated IPv4 prefix of this length. Needs `delegated_prefixes`.
    pub ipv4_delegated_prefix_length: Option<u8>,
    /// Ask for a delegated IPv6 prefix of this length. Needs `delegated_prefixes`.
    pub ipv6_delegated_prefix_length: Option<u8>,
}

/// One host interface and the segments it is attached to, as NICo intends them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointSpec {
    /// NICo's id of the endpoint, stable per host interface. It is reused when the host moves to
    /// another tenant.
    pub nico_endpoint_id: String,
    /// The host the interface belongs to.
    pub host: HostRef,
    /// The host interface.
    pub interface: InterfaceRef,
    /// Ensuring the endpoint converges its attachments to exactly these. Empty isolates it.
    pub attachments: Vec<AttachmentSpec>,
}

/// An address the provider allocated to an attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allocation {
    /// The address. On a routed segment, the upper address of the attachment's link.
    pub address: IpAddr,
    /// Length of the segment prefix the address is in, or on a routed segment of the link: 31
    /// for IPv4, 127 for IPv6.
    pub prefix_length: u8,
    /// The segment's gateway, or on a routed segment the lower address of the link.
    pub gateway: IpAddr,
    /// The provider's handle for the allocation, the same until the attachment is removed.
    pub handle: String,
}

/// An attachment as the provider reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// NICo's id of the segment.
    pub nico_segment_id: String,
    /// How far the attachment is realized.
    pub status: ObjectStatus,
    /// The 802.1q tag the host uses for the attachment, or `None` when it is untagged.
    pub vlan: Option<u16>,
    /// One per family the segment allocates.
    pub addresses: Vec<Allocation>,
    /// The delegated prefixes the attachment asked for.
    pub delegated_prefixes: Vec<IpNetwork>,
}

/// An endpoint as the provider reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// NICo's id of the endpoint.
    pub nico_endpoint_id: String,
    /// The provider's handle.
    pub handle: String,
    /// Ready when every attachment in the spec is realized and every removed one is gone from
    /// the fabric.
    pub status: ObjectStatus,
    /// The attachments of the spec.
    pub attachments: Vec<Attachment>,
}
