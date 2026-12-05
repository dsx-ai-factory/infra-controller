// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use std::{fmt, mem};

use async_trait::async_trait;
use carbide_network_provider_api::CONTRACT_VERSION;
use ipnetwork::{IpNetwork, Ipv4Network, Ipv6Network};
use tokio::time::Instant;

use crate::{
    Allocation, Attachment, AttachmentSpec, Capabilities, Endpoint, EndpointSpec, HostRef,
    InterfaceRef, NetworkProvider, NetworkProviderError, ObjectRef, ObjectStatus, Segment,
    SegmentMode, SegmentPrefix, SegmentSpec, State, Vpc, VpcSpec,
};

/// A provider that keeps VPCs, segments and endpoints in memory and never touches a fabric. It is
/// the reference implementation of the contract and a test double for NICo.
///
/// Ensure and Delete record intent and answer with the object pending. The fabric catches up
/// after [`InMemoryConfig::realize_delay`], removing an endpoint's old attachments before it adds
/// new ones. Segment and delegated prefixes are carved from the configured pools, endpoint
/// addresses from their segment's prefix, and both go back when the fabric no longer uses them.
/// Objects are found by NICo id; handles are returned but not checked.
#[derive(Debug)]
pub struct InMemoryNetworkProvider {
    state: Mutex<ProviderState>,
}

/// How an [`InMemoryNetworkProvider`] behaves.
#[derive(Debug, Clone)]
pub struct InMemoryConfig {
    /// What the provider declares. Calls that need anything else are refused.
    pub capabilities: Capabilities,
    /// Supernet that IPv4 segment and delegated prefixes are carved from.
    pub ipv4_pool: Ipv4Network,
    /// Supernet for IPv6, or `None` for a provider without IPv6.
    pub ipv6_pool: Option<Ipv6Network>,
    /// How long after a change the fabric has it. The change is realized on the first call after
    /// the delay.
    pub realize_delay: Duration,
    /// The host interfaces the provider can map to a switch port, or `None` to map any.
    pub cabling: Option<Vec<CabledInterface>>,
}

impl InMemoryConfig {
    /// A provider that declares every capability its pools support except overlapping
    /// addresses, maps any host interface and realizes changes on the next call.
    pub fn new(ipv4_pool: Ipv4Network, ipv6_pool: Option<Ipv6Network>) -> Self {
        Self {
            capabilities: Capabilities {
                contract_version: CONTRACT_VERSION.to_owned(),
                adapter: "in-memory".to_owned(),
                ipv4: true,
                ipv6: ipv6_pool.is_some(),
                bridged_segments: true,
                routed_segments: true,
                tagged_attachments: true,
                delegated_prefixes: true,
                // Every VPC allocates from the same pools.
                overlapping_addresses: false,
                peering: true,
                dhcp_relay: true,
            },
            ipv4_pool,
            ipv6_pool,
            realize_delay: Duration::ZERO,
            cabling: None,
        }
    }
}

/// A host interface the in-memory provider can map to a switch port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CabledInterface {
    /// NICo's id of the host.
    pub nico_machine_id: String,
    /// The interface's name.
    pub interface: String,
}

/// A change to the in-memory fabric, which a real provider makes with a downstream write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The NICo request id that caused it.
    pub request_id: String,
    /// What changed.
    pub action: Action,
}

/// What a [`Change`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Created or reconfigured the VPC with this NICo id.
    ApplyVpc(String),
    /// Removed the VPC with this NICo id.
    RemoveVpc(String),
    /// Created or reconfigured the segment with this NICo id.
    ApplySegment(String),
    /// Removed the segment with this NICo id.
    RemoveSegment(String),
    /// Attached an endpoint to a segment.
    Attach {
        /// NICo's id of the endpoint.
        endpoint: String,
        /// NICo's id of the segment.
        segment: String,
    },
    /// Detached an endpoint from a segment.
    Detach {
        /// NICo's id of the endpoint.
        endpoint: String,
        /// NICo's id of the segment.
        segment: String,
    },
}

#[derive(Debug)]
struct ProviderState {
    capabilities: Capabilities,
    realize_delay: Duration,
    cabling: Option<Vec<CabledInterface>>,
    pools: Pools,
    // Endpoint addresses in use, in every segment.
    hosts: BTreeSet<IpAddr>,
    vpcs: BTreeMap<String, Record<VpcSpec>>,
    segments: BTreeMap<String, SegmentRecord>,
    endpoints: BTreeMap<String, EndpointRecord>,
    changes: Vec<Change>,
    handles: Handles,
}

// An object's intent and how much of it the fabric has.
#[derive(Debug)]
struct Record<S> {
    handle: String,
    // `None` once deleted. The record goes when the fabric no longer has the object either.
    intent: Option<S>,
    realized: Option<S>,
    // The request that last changed `intent`, recorded on the change that realizes it.
    request_id: String,
    // When `intent` last changed, which the realize delay counts from.
    changed: Instant,
}

#[derive(Debug)]
struct SegmentRecord {
    // Only `dhcp_relay` and `service_prefixes` can change after creation, so the prefixes, and
    // the addresses endpoints hold in them, stay valid.
    created: SegmentSpec,
    prefixes: Vec<SegmentPrefix>,
    record: Record<SegmentSpec>,
}

#[derive(Debug)]
struct EndpointRecord {
    handle: String,
    deleted: bool,
    // The attachments of the spec, in its order.
    attachments: Vec<AttachmentRecord>,
    // Removed attachments the fabric still has.
    removing: Vec<AttachmentRecord>,
    changed: Instant,
}

#[derive(Debug)]
struct AttachmentRecord {
    spec: AttachmentSpec,
    // The request that added the attachment, or that removed it once it is in `removing`.
    request_id: String,
    realized: bool,
    vlan: Option<u16>,
    addresses: Vec<Allocation>,
    delegated_prefixes: Vec<IpNetwork>,
}

// Supernets that segment and delegated prefixes are carved from, first fit.
#[derive(Debug)]
struct Pools {
    supernets: Vec<IpNetwork>,
    used: BTreeSet<IpNetwork>,
}

// Opaque handles, where a real provider would return its own object ids.
#[derive(Debug, Default)]
struct Handles(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Ipv4,
    Ipv6,
}

impl InMemoryNetworkProvider {
    /// A provider with an empty fabric.
    pub fn new(config: InMemoryConfig) -> Self {
        let supernets = [
            Some(config.ipv4_pool.into()),
            config.ipv6_pool.map(Into::into),
        ];
        Self {
            state: Mutex::new(ProviderState {
                capabilities: config.capabilities,
                realize_delay: config.realize_delay,
                cabling: config.cabling,
                pools: Pools {
                    supernets: supernets.into_iter().flatten().collect(),
                    used: BTreeSet::new(),
                },
                hosts: BTreeSet::new(),
                vpcs: BTreeMap::new(),
                segments: BTreeMap::new(),
                endpoints: BTreeMap::new(),
                changes: Vec::new(),
                handles: Handles::default(),
            }),
        }
    }

    /// Every change made to the fabric so far, oldest first. A real provider's downstream writes
    /// are not visible through the contract, so tests read them here.
    pub fn changes(&self) -> Vec<Change> {
        let mut state = self.state();
        state.realize();
        state.changes.clone()
    }

    fn state(&self) -> MutexGuard<'_, ProviderState> {
        self.state
            .lock()
            .expect("in-memory provider state poisoned; a panic left it inconsistent")
    }

    // Every call goes through here, so each one sees the changes whose delay has passed.
    fn call<T>(
        &self,
        apply: impl FnOnce(&mut ProviderState) -> Result<T, NetworkProviderError>,
    ) -> Result<T, NetworkProviderError> {
        let mut state = self.state();
        state.realize();
        let result = apply(&mut state)?;
        state.forget_removed();
        Ok(result)
    }
}

impl ProviderState {
    // Brings the fabric to the recorded intent, for changes whose delay has passed.
    fn realize(&mut self) {
        let now = Instant::now();
        let delay = self.realize_delay;
        let due = |changed: Instant| changed + delay <= now;

        for (id, vpc) in &mut self.vpcs {
            if vpc.intent != vpc.realized && due(vpc.changed) {
                let action = match vpc.intent {
                    Some(_) => Action::ApplyVpc(id.clone()),
                    None => Action::RemoveVpc(id.clone()),
                };
                self.changes.push(vpc.change(action));
                vpc.realized = vpc.intent.clone();
            }
        }
        for (id, segment) in &mut self.segments {
            let record = &mut segment.record;
            // A segment goes on the fabric after its VPC.
            let vpc_realized = self
                .vpcs
                .get(&segment.created.nico_vpc_id)
                .is_some_and(|vpc| vpc.realized.is_some());
            if record.intent != record.realized
                && due(record.changed)
                && (vpc_realized || record.intent.is_none())
            {
                let action = match record.intent {
                    Some(_) => Action::ApplySegment(id.clone()),
                    None => Action::RemoveSegment(id.clone()),
                };
                self.changes.push(record.change(action));
                record.realized = record.intent.clone();
            }
        }
        let mut released = Vec::new();
        for (id, endpoint) in &mut self.endpoints {
            if !due(endpoint.changed) {
                continue;
            }
            // Removals go first (invariant 6), so the endpoint never reaches an old segment and a
            // new one at once.
            for attachment in endpoint.removing.drain(..) {
                self.changes.push(Change {
                    request_id: attachment.request_id.clone(),
                    action: Action::Detach {
                        endpoint: id.clone(),
                        segment: attachment.spec.nico_segment_id.clone(),
                    },
                });
                released.push(attachment);
            }
            for attachment in &mut endpoint.attachments {
                let segment_realized = self
                    .segments
                    .get(&attachment.spec.nico_segment_id)
                    .is_some_and(|segment| segment.record.realized.is_some());
                if !attachment.realized && segment_realized {
                    self.changes.push(Change {
                        request_id: attachment.request_id.clone(),
                        action: Action::Attach {
                            endpoint: id.clone(),
                            segment: attachment.spec.nico_segment_id.clone(),
                        },
                    });
                    attachment.realized = true;
                }
            }
        }
        for attachment in released {
            self.release(attachment);
        }
        self.forget_removed();
    }

    // Drops objects that are neither intended nor on the fabric, releasing their prefixes.
    fn forget_removed(&mut self) {
        self.vpcs.retain(|_, vpc| !vpc.is_gone());
        for (_, segment) in self
            .segments
            .extract_if(.., |_, segment| segment.record.is_gone())
        {
            for prefix in segment.prefixes {
                self.pools.release(prefix.prefix);
            }
        }
        self.endpoints
            .retain(|_, endpoint| !endpoint.deleted || !endpoint.removing.is_empty());
    }

    fn ensure_vpc(
        &mut self,
        spec: &VpcSpec,
        request_id: &str,
    ) -> Result<Vpc, NetworkProviderError> {
        require("nico_vpc_id", &spec.nico_vpc_id)?;
        if !spec.import_from.is_empty() && !self.capabilities.peering {
            return Err(NetworkProviderError::Unsupported("peering".to_owned()));
        }
        let vpc = self
            .vpcs
            .entry(spec.nico_vpc_id.clone())
            .or_insert_with(|| Record::new(self.handles.next("vpc")));
        vpc.set(Some(spec.clone()), request_id);
        Ok(vpc.vpc(&spec.nico_vpc_id))
    }

    fn delete_vpc(&mut self, id: &str, request_id: &str) -> Result<(), NetworkProviderError> {
        if self
            .segments
            .values()
            .any(|segment| segment.created.nico_vpc_id == id)
        {
            return Err(NetworkProviderError::FailedPrecondition(format!(
                "VPC {id} still has segments"
            )));
        }
        if let Some(vpc) = self.vpcs.get_mut(id) {
            vpc.set(None, request_id);
        }
        Ok(())
    }

    fn ensure_segment(
        &mut self,
        spec: &SegmentSpec,
        request_id: &str,
    ) -> Result<Segment, NetworkProviderError> {
        require("nico_segment_id", &spec.nico_segment_id)?;
        let (mode_declared, mode) = match spec.mode {
            SegmentMode::Bridged => (self.capabilities.bridged_segments, "bridged_segments"),
            SegmentMode::Routed => (self.capabilities.routed_segments, "routed_segments"),
        };
        if !mode_declared {
            return Err(NetworkProviderError::Unsupported(mode.to_owned()));
        }
        if !spec.dhcp_relay.is_empty() && !self.capabilities.dhcp_relay {
            return Err(NetworkProviderError::Unsupported("dhcp_relay".to_owned()));
        }
        let families: Vec<(Family, u8)> = [
            (Family::Ipv4, spec.ipv4, spec.ipv4_prefix_length),
            (Family::Ipv6, spec.ipv6, spec.ipv6_prefix_length),
        ]
        .into_iter()
        .filter(|&(_, wanted, _)| wanted)
        .map(|(family, _, length)| (family, length.unwrap_or(family.default_length(&self.pools))))
        .collect();
        if families.is_empty() {
            return Err(NetworkProviderError::Invalid(
                "a segment needs at least one address family".to_owned(),
            ));
        }
        for &(family, length) in &families {
            if !family.declared(&self.capabilities) {
                return Err(NetworkProviderError::Unsupported(family.to_string()));
            }
            // The first host address is the gateway, and an endpoint needs another one.
            if length > family.max_length() - 2 {
                return Err(NetworkProviderError::Invalid(format!(
                    "a /{length} {family} segment has no room for a gateway and a host"
                )));
            }
        }
        if !self
            .vpcs
            .get(&spec.nico_vpc_id)
            .is_some_and(|vpc| vpc.intent.is_some())
        {
            return Err(NetworkProviderError::NotFound(format!(
                "VPC {}",
                spec.nico_vpc_id
            )));
        }
        if let Some(segment) = self.segments.get_mut(&spec.nico_segment_id) {
            let mutable_only = SegmentSpec {
                dhcp_relay: spec.dhcp_relay.clone(),
                service_prefixes: spec.service_prefixes.clone(),
                ..segment.created.clone()
            };
            if mutable_only != *spec {
                return Err(NetworkProviderError::Invalid(format!(
                    "only dhcp_relay and service_prefixes of segment {} can change",
                    spec.nico_segment_id
                )));
            }
            segment.record.set(Some(spec.clone()), request_id);
            return Ok(segment.segment(&spec.nico_segment_id));
        }

        let mut prefixes = Vec::new();
        for (family, length) in families {
            match self.pools.carve(family, length) {
                Ok(prefix) => prefixes.push(SegmentPrefix {
                    prefix,
                    gateway: first_host(prefix),
                }),
                Err(error) => {
                    for prefix in prefixes {
                        self.pools.release(prefix.prefix);
                    }
                    return Err(error);
                }
            }
        }
        let mut record = Record::new(self.handles.next("segment"));
        record.set(Some(spec.clone()), request_id);
        let segment = SegmentRecord {
            created: spec.clone(),
            prefixes,
            record,
        };
        let view = segment.segment(&spec.nico_segment_id);
        self.segments.insert(spec.nico_segment_id.clone(), segment);
        Ok(view)
    }

    fn delete_segment(&mut self, id: &str, request_id: &str) -> Result<(), NetworkProviderError> {
        if self
            .endpoints
            .values()
            .any(|endpoint| endpoint.attached_to(id))
        {
            return Err(NetworkProviderError::FailedPrecondition(format!(
                "an endpoint is still attached to segment {id}"
            )));
        }
        if let Some(segment) = self.segments.get_mut(id) {
            segment.record.set(None, request_id);
        }
        Ok(())
    }

    fn ensure_endpoint(
        &mut self,
        spec: &EndpointSpec,
        request_id: &str,
    ) -> Result<Endpoint, NetworkProviderError> {
        require("nico_endpoint_id", &spec.nico_endpoint_id)?;
        self.check_attachments(spec)?;
        let id = &spec.nico_endpoint_id;

        // An attachment the endpoint holds, or one whose removal has not taken effect, is kept
        // rather than allocated again (invariants 3 and 5).
        let current = self.endpoints.get(id);
        let held: Vec<&AttachmentRecord> = current
            .into_iter()
            .flat_map(|endpoint| endpoint.attachments.iter().chain(&endpoint.removing))
            .collect();
        let new: Vec<&AttachmentSpec> = spec
            .attachments
            .iter()
            .filter(|wanted| !held.iter().any(|attachment| attachment.spec == **wanted))
            .collect();
        // Tags the fabric still carries stay taken until their attachment is gone.
        let mut vlans: BTreeSet<u16> = held
            .iter()
            .filter_map(|attachment| attachment.vlan)
            .collect();
        // Removals take effect before additions (invariant 6), so the added attachments can use
        // what only removed ones hold. For everyone else it stays taken until the removal.
        let (staying, leaving): (Vec<_>, Vec<_>) = held
            .into_iter()
            .partition(|attachment| spec.attachments.contains(&attachment.spec));
        let addresses = |records: &[&AttachmentRecord]| -> BTreeSet<IpAddr> {
            records
                .iter()
                .flat_map(|record| &record.addresses)
                .map(|allocation| allocation.address)
                .collect()
        };
        let prefixes = |records: &[&AttachmentRecord]| -> BTreeSet<IpNetwork> {
            records
                .iter()
                .flat_map(|record| &record.delegated_prefixes)
                .copied()
                .collect()
        };
        let freed_addresses: Vec<IpAddr> = addresses(&leaving)
            .difference(&addresses(&staying))
            .copied()
            .collect();
        let freed_prefixes: Vec<IpNetwork> = prefixes(&leaving)
            .difference(&prefixes(&staying))
            .copied()
            .collect();
        for address in &freed_addresses {
            self.hosts.remove(address);
        }
        for prefix in &freed_prefixes {
            self.pools.release(*prefix);
        }
        let mut added = Vec::new();
        let mut allocated = Ok(());
        for wanted in new {
            let mut attachment = AttachmentRecord {
                spec: wanted.clone(),
                request_id: request_id.to_owned(),
                realized: false,
                vlan: None,
                addresses: Vec::new(),
                delegated_prefixes: Vec::new(),
            };
            allocated = self.allocate(&mut attachment, &mut vlans);
            added.push(attachment);
            if allocated.is_err() {
                break;
            }
        }
        self.hosts.extend(freed_addresses);
        self.pools.used.extend(freed_prefixes);
        if let Err(error) = allocated {
            for attachment in added {
                self.release(attachment);
            }
            return Err(error);
        }

        let endpoint = self
            .endpoints
            .entry(id.clone())
            .or_insert_with(|| EndpointRecord {
                handle: self.handles.next("endpoint"),
                deleted: false,
                attachments: Vec::new(),
                removing: Vec::new(),
                changed: Instant::now(),
            });
        let wanted = |attachment: &AttachmentRecord| spec.attachments.contains(&attachment.spec);
        let (kept, dropped): (Vec<_>, Vec<_>) = mem::take(&mut endpoint.attachments)
            .into_iter()
            .partition(wanted);
        let (restored, removing): (Vec<_>, Vec<_>) = mem::take(&mut endpoint.removing)
            .into_iter()
            .partition(wanted);
        endpoint.removing = removing;
        if endpoint.deleted || !added.is_empty() || !dropped.is_empty() {
            endpoint.changed = Instant::now();
        }
        endpoint.deleted = false;
        let released = endpoint.remove(dropped, request_id);
        let mut attachments: Vec<_> = kept.into_iter().chain(restored).chain(added).collect();
        attachments.sort_by_key(|attachment| {
            spec.attachments
                .iter()
                .position(|wanted| *wanted == attachment.spec)
        });
        endpoint.attachments = attachments;
        let view = endpoint.endpoint(id);
        for attachment in released {
            self.release(attachment);
        }
        Ok(view)
    }

    fn check_attachments(&self, spec: &EndpointSpec) -> Result<(), NetworkProviderError> {
        let capabilities = &self.capabilities;
        let mut segments = BTreeSet::new();
        for attachment in &spec.attachments {
            let segment = &attachment.nico_segment_id;
            if !segments.insert(segment) {
                return Err(NetworkProviderError::Invalid(format!(
                    "attachment to segment {segment} is listed twice"
                )));
            }
            if attachment.tagged && !capabilities.tagged_attachments {
                return Err(NetworkProviderError::Unsupported(
                    "tagged_attachments".to_owned(),
                ));
            }
            for (family, length) in delegated(attachment) {
                if length.is_none() {
                    continue;
                }
                if !capabilities.delegated_prefixes {
                    return Err(NetworkProviderError::Unsupported(
                        "delegated_prefixes".to_owned(),
                    ));
                }
                if !family.declared(capabilities) {
                    return Err(NetworkProviderError::Unsupported(family.to_string()));
                }
            }
            if !self
                .segments
                .get(segment)
                .is_some_and(|segment| segment.record.intent.is_some())
            {
                return Err(NetworkProviderError::NotFound(format!("segment {segment}")));
            }
        }
        if spec
            .attachments
            .iter()
            .filter(|attachment| !attachment.tagged)
            .count()
            > 1
        {
            return Err(NetworkProviderError::Invalid(
                "at most one attachment of an endpoint can be untagged".to_owned(),
            ));
        }
        // Isolating is never refused (invariant 6), even for an interface the provider cannot map.
        if spec.attachments.is_empty() {
            return Ok(());
        }
        let cabled = self.cabling.as_ref().is_none_or(|cabling| {
            cabling
                .iter()
                .any(|cabled| cabled.matches(&spec.host, &spec.interface))
        });
        if !cabled {
            return Err(NetworkProviderError::FailedPrecondition(format!(
                "interface {} of host {} is not cabled to the fabric",
                spec.interface.name, spec.host.nico_machine_id
            )));
        }
        Ok(())
    }

    // Allocates the attachment's VLAN tag, an address in each prefix of its segment and its
    // delegated prefixes. On failure the caller releases what was allocated.
    fn allocate(
        &mut self,
        attachment: &mut AttachmentRecord,
        vlans: &mut BTreeSet<u16>,
    ) -> Result<(), NetworkProviderError> {
        let spec = &attachment.spec;
        if spec.tagged {
            // VLAN 1 is the default VLAN on most switches, so tags start above it.
            let vlan = (2..=4094)
                .find(|vlan| !vlans.contains(vlan))
                .ok_or_else(|| {
                    NetworkProviderError::Exhausted("no VLAN tag left on the endpoint".to_owned())
                })?;
            vlans.insert(vlan);
            attachment.vlan = Some(vlan);
        }
        // check_attachments found the segment.
        let segment = &self.segments[&spec.nico_segment_id];
        for prefix in &segment.prefixes {
            let broadcast = prefix.prefix.is_ipv4().then(|| prefix.prefix.broadcast());
            // The first two addresses are the subnet's own and the gateway.
            let address = prefix
                .prefix
                .iter()
                .skip(2)
                .filter(|address| Some(*address) != broadcast)
                .find(|address| !self.hosts.contains(address))
                .ok_or_else(|| {
                    NetworkProviderError::Exhausted(format!(
                        "no free address left in {} of segment {}",
                        prefix.prefix, spec.nico_segment_id
                    ))
                })?;
            self.hosts.insert(address);
            attachment.addresses.push(Allocation {
                address,
                prefix_length: prefix.prefix.prefix(),
                gateway: prefix.gateway,
                handle: self.handles.next("allocation"),
            });
        }
        for (family, length) in delegated(spec) {
            if let Some(length) = length {
                attachment
                    .delegated_prefixes
                    .push(self.pools.carve(family, length)?);
            }
        }
        Ok(())
    }

    // A replacement can hold what the attachment it replaced did (see ensure_endpoint), so only
    // what no other attachment holds goes back.
    fn release(&mut self, attachment: AttachmentRecord) {
        let others: Vec<&AttachmentRecord> = self
            .endpoints
            .values()
            .flat_map(|endpoint| endpoint.attachments.iter().chain(&endpoint.removing))
            .collect();
        for allocation in attachment.addresses {
            let shared = others
                .iter()
                .flat_map(|other| &other.addresses)
                .any(|held| held.address == allocation.address);
            if !shared {
                self.hosts.remove(&allocation.address);
            }
        }
        for prefix in attachment.delegated_prefixes {
            let shared = others
                .iter()
                .any(|other| other.delegated_prefixes.contains(&prefix));
            if !shared {
                self.pools.release(prefix);
            }
        }
    }

    fn delete_endpoint(&mut self, id: &str, request_id: &str) -> Result<(), NetworkProviderError> {
        let Some(endpoint) = self.endpoints.get_mut(id) else {
            return Ok(());
        };
        let attachments = mem::take(&mut endpoint.attachments);
        // A retried delete must not restart the delay of the detach it is waiting for.
        if !endpoint.deleted {
            endpoint.changed = Instant::now();
        }
        endpoint.deleted = true;
        for attachment in endpoint.remove(attachments, request_id) {
            self.release(attachment);
        }
        Ok(())
    }

    fn vpcs(&self) -> Vec<Vpc> {
        self.vpcs.iter().map(|(id, vpc)| vpc.vpc(id)).collect()
    }

    fn segments(&self, nico_vpc_id: Option<&str>) -> Vec<Segment> {
        self.segments
            .iter()
            .filter(|(_, segment)| nico_vpc_id.is_none_or(|vpc| segment.created.nico_vpc_id == vpc))
            .map(|(id, segment)| segment.segment(id))
            .collect()
    }

    fn endpoints(&self, nico_segment_id: Option<&str>) -> Vec<Endpoint> {
        self.endpoints
            .iter()
            .filter(|(_, endpoint)| {
                nico_segment_id.is_none_or(|segment| endpoint.attached_to(segment))
            })
            .map(|(id, endpoint)| endpoint.endpoint(id))
            .collect()
    }
}

fn require(field: &str, value: &str) -> Result<(), NetworkProviderError> {
    if value.is_empty() {
        return Err(NetworkProviderError::Invalid(format!(
            "{field} is required"
        )));
    }
    Ok(())
}

fn status(ready: bool) -> ObjectStatus {
    if ready {
        ObjectStatus {
            state: State::Ready,
            message: String::new(),
        }
    } else {
        ObjectStatus {
            state: State::Pending,
            message: "waiting for the fabric".to_owned(),
        }
    }
}

fn delegated(attachment: &AttachmentSpec) -> [(Family, Option<u8>); 2] {
    [
        (Family::Ipv4, attachment.ipv4_delegated_prefix_length),
        (Family::Ipv6, attachment.ipv6_delegated_prefix_length),
    ]
}

// The gateway's address, the first after the subnet's own. Segment prefixes are never so long
// that it does not exist.
fn first_host(prefix: IpNetwork) -> IpAddr {
    match prefix.network() {
        IpAddr::V4(network) => Ipv4Addr::from_bits(network.to_bits() + 1).into(),
        IpAddr::V6(network) => Ipv6Addr::from_bits(network.to_bits() + 1).into(),
    }
}

fn bits(address: IpAddr) -> u128 {
    match address {
        IpAddr::V4(address) => address.to_bits().into(),
        IpAddr::V6(address) => address.to_bits(),
    }
}

impl<S: PartialEq> Record<S> {
    fn new(handle: String) -> Self {
        Self {
            handle,
            intent: None,
            realized: None,
            request_id: String::new(),
            changed: Instant::now(),
        }
    }

    // A repeat of the current intent changes nothing, so it adds nothing to realize.
    fn set(&mut self, intent: Option<S>, request_id: &str) {
        if self.intent != intent {
            self.intent = intent;
            self.request_id = request_id.to_owned();
            self.changed = Instant::now();
        }
    }

    fn change(&self, action: Action) -> Change {
        Change {
            request_id: self.request_id.clone(),
            action,
        }
    }

    fn is_gone(&self) -> bool {
        self.intent.is_none() && self.realized.is_none()
    }

    fn status(&self) -> ObjectStatus {
        status(self.intent == self.realized)
    }
}

impl Record<VpcSpec> {
    fn vpc(&self, id: &str) -> Vpc {
        Vpc {
            nico_vpc_id: id.to_owned(),
            handle: self.handle.clone(),
            status: self.status(),
        }
    }
}

impl SegmentRecord {
    fn segment(&self, id: &str) -> Segment {
        Segment {
            nico_segment_id: id.to_owned(),
            nico_vpc_id: self.created.nico_vpc_id.clone(),
            handle: self.record.handle.clone(),
            status: self.record.status(),
            // The contract reports a segment's prefixes once the fabric has it.
            prefixes: if self.record.realized.is_some() {
                self.prefixes.clone()
            } else {
                Vec::new()
            },
        }
    }
}

impl EndpointRecord {
    fn endpoint(&self, id: &str) -> Endpoint {
        let ready = self.removing.is_empty()
            && self
                .attachments
                .iter()
                .all(|attachment| attachment.realized);
        Endpoint {
            nico_endpoint_id: id.to_owned(),
            handle: self.handle.clone(),
            status: status(ready),
            attachments: self
                .attachments
                .iter()
                .map(|attachment| Attachment {
                    nico_segment_id: attachment.spec.nico_segment_id.clone(),
                    status: status(attachment.realized),
                    vlan: attachment.vlan,
                    addresses: attachment.addresses.clone(),
                    delegated_prefixes: attachment.delegated_prefixes.clone(),
                })
                .collect(),
        }
    }

    // Whether the endpoint reaches the segment, or will once its intent is realized.
    fn attached_to(&self, segment: &str) -> bool {
        self.attachments
            .iter()
            .chain(&self.removing)
            .any(|attachment| attachment.spec.nico_segment_id == segment)
    }

    // Queues `dropped` for removal from the fabric. Returns those the fabric never had, whose
    // allocations can go right away.
    fn remove(
        &mut self,
        dropped: Vec<AttachmentRecord>,
        request_id: &str,
    ) -> Vec<AttachmentRecord> {
        let (realized, unrealized): (Vec<_>, Vec<_>) = dropped
            .into_iter()
            .partition(|attachment| attachment.realized);
        self.removing
            .extend(realized.into_iter().map(|attachment| AttachmentRecord {
                request_id: request_id.to_owned(),
                ..attachment
            }));
        unrealized
    }
}

impl CabledInterface {
    fn matches(&self, host: &HostRef, interface: &InterfaceRef) -> bool {
        self.nico_machine_id == host.nico_machine_id && self.interface == interface.name
    }
}

impl Pools {
    fn carve(&mut self, family: Family, length: u8) -> Result<IpNetwork, NetworkProviderError> {
        let supernet = *self
            .supernets
            .iter()
            .find(|supernet| Family::of(supernet) == family)
            .ok_or_else(|| NetworkProviderError::Unsupported(format!("{family} without a pool")))?;
        if length < supernet.prefix() || length > family.max_length() {
            return Err(NetworkProviderError::Invalid(format!(
                "a /{length} does not fit in the pool {supernet}"
            )));
        }
        let prefix = self.first_free(supernet, length).ok_or_else(|| {
            NetworkProviderError::Exhausted(format!("no /{length} left in the pool {supernet}"))
        })?;
        self.used.insert(prefix);
        Ok(prefix)
    }

    fn first_free(&self, supernet: IpNetwork, length: u8) -> Option<IpNetwork> {
        let size = 1u128.checked_shl(u32::from(Family::of(&supernet).max_length() - length))?;
        let last = bits(supernet.broadcast());
        let mut start = bits(supernet.network());
        loop {
            let address = match supernet {
                IpNetwork::V4(_) => Ipv4Addr::from_bits(u32::try_from(start).ok()?).into(),
                IpNetwork::V6(_) => Ipv6Addr::from_bits(start).into(),
            };
            let candidate = IpNetwork::new(address, length).ok()?;
            if bits(candidate.broadcast()) > last {
                return None;
            }
            let overlap = self
                .used
                .iter()
                .find(|used| used.contains(address) || candidate.contains(used.network()));
            match overlap {
                None => return Some(candidate),
                // Prefixes are aligned blocks, so the next candidate that can fit starts after
                // the larger of the two.
                Some(used) => {
                    start = start
                        .checked_add(size)?
                        .max(bits(used.broadcast()).checked_add(1)?);
                }
            }
        }
    }

    fn release(&mut self, prefix: IpNetwork) {
        self.used.remove(&prefix);
    }
}

impl Handles {
    fn next(&mut self, kind: &str) -> String {
        self.0 += 1;
        format!("{kind}-{}", self.0)
    }
}

impl Family {
    fn of(network: &IpNetwork) -> Self {
        match network {
            IpNetwork::V4(_) => Self::Ipv4,
            IpNetwork::V6(_) => Self::Ipv6,
        }
    }

    fn max_length(self) -> u8 {
        match self {
            Self::Ipv4 => 32,
            Self::Ipv6 => 128,
        }
    }

    // The prefix length of a segment that leaves the choice to the provider. A pool smaller
    // than that is handed out whole.
    fn default_length(self, pools: &Pools) -> u8 {
        let length = match self {
            Self::Ipv4 => 24,
            Self::Ipv6 => 64,
        };
        pools
            .supernets
            .iter()
            .filter(|supernet| Self::of(supernet) == self)
            .map(IpNetwork::prefix)
            .fold(length, u8::max)
    }

    fn declared(self, capabilities: &Capabilities) -> bool {
        match self {
            Self::Ipv4 => capabilities.ipv4,
            Self::Ipv6 => capabilities.ipv6,
        }
    }
}

// The capability names, which refusals carry.
impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
        })
    }
}

#[async_trait]
impl NetworkProvider for InMemoryNetworkProvider {
    async fn get_capabilities(&self) -> Result<Capabilities, NetworkProviderError> {
        self.call(|state| Ok(state.capabilities.clone()))
    }

    async fn ensure_vpc(
        &self,
        vpc: &VpcSpec,
        request_id: &str,
    ) -> Result<Vpc, NetworkProviderError> {
        self.call(|state| state.ensure_vpc(vpc, request_id))
    }

    async fn delete_vpc(
        &self,
        vpc: &ObjectRef,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        self.call(|state| state.delete_vpc(&vpc.nico_id, request_id))
    }

    async fn get_vpc(&self, vpc: &ObjectRef) -> Result<Option<Vpc>, NetworkProviderError> {
        self.call(|state| {
            Ok(state
                .vpcs
                .get(&vpc.nico_id)
                .map(|record| record.vpc(&vpc.nico_id)))
        })
    }

    async fn list_vpcs(&self) -> Result<Vec<Vpc>, NetworkProviderError> {
        self.call(|state| Ok(state.vpcs()))
    }

    async fn ensure_segment(
        &self,
        segment: &SegmentSpec,
        request_id: &str,
    ) -> Result<Segment, NetworkProviderError> {
        self.call(|state| state.ensure_segment(segment, request_id))
    }

    async fn delete_segment(
        &self,
        segment: &ObjectRef,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        self.call(|state| state.delete_segment(&segment.nico_id, request_id))
    }

    async fn get_segment(
        &self,
        segment: &ObjectRef,
    ) -> Result<Option<Segment>, NetworkProviderError> {
        self.call(|state| {
            Ok(state
                .segments
                .get(&segment.nico_id)
                .map(|record| record.segment(&segment.nico_id)))
        })
    }

    async fn list_segments(
        &self,
        nico_vpc_id: Option<&str>,
    ) -> Result<Vec<Segment>, NetworkProviderError> {
        self.call(|state| Ok(state.segments(nico_vpc_id)))
    }

    async fn ensure_endpoint(
        &self,
        endpoint: &EndpointSpec,
        request_id: &str,
    ) -> Result<Endpoint, NetworkProviderError> {
        self.call(|state| state.ensure_endpoint(endpoint, request_id))
    }

    async fn delete_endpoint(
        &self,
        endpoint: &ObjectRef,
        request_id: &str,
    ) -> Result<(), NetworkProviderError> {
        self.call(|state| state.delete_endpoint(&endpoint.nico_id, request_id))
    }

    async fn get_endpoint(
        &self,
        endpoint: &ObjectRef,
    ) -> Result<Option<Endpoint>, NetworkProviderError> {
        self.call(|state| {
            Ok(state
                .endpoints
                .get(&endpoint.nico_id)
                .map(|record| record.endpoint(&endpoint.nico_id)))
        })
    }

    async fn list_endpoints(
        &self,
        nico_segment_id: Option<&str>,
    ) -> Result<Vec<Endpoint>, NetworkProviderError> {
        self.call(|state| Ok(state.endpoints(nico_segment_id)))
    }
}

#[cfg(test)]
mod tests {
    use mac_address::MacAddress;

    use super::*;
    use crate::conformance::{Fixture, verify_provider};

    // Pools with room for the conformance suite's two /28 segments and two /28s to delegate, so
    // an attachment that is never released runs out. Only the fixture's interfaces are cabled.
    fn conformance_config(fixture: &Fixture) -> InMemoryConfig {
        InMemoryConfig {
            cabling: Some(
                fixture
                    .interfaces
                    .iter()
                    .map(|cabled| CabledInterface {
                        nico_machine_id: cabled.host.nico_machine_id.clone(),
                        interface: cabled.interface.name.clone(),
                    })
                    .collect(),
            ),
            ..InMemoryConfig::new(
                "192.0.2.0/26".parse().expect("valid pool"),
                Some("2001:db8::/48".parse().expect("valid pool")),
            )
        }
    }

    fn provider(realize_delay: Duration) -> InMemoryNetworkProvider {
        InMemoryNetworkProvider::new(InMemoryConfig {
            realize_delay,
            ..InMemoryConfig::new("192.0.2.0/24".parse().expect("valid pool"), None)
        })
    }

    fn vpc() -> VpcSpec {
        VpcSpec {
            nico_vpc_id: "vpc".to_owned(),
            tenant: "tenant".to_owned(),
            name: "vpc".to_owned(),
            import_from: BTreeSet::new(),
        }
    }

    fn segment(id: &str) -> SegmentSpec {
        SegmentSpec {
            nico_segment_id: id.to_owned(),
            nico_vpc_id: "vpc".to_owned(),
            mode: SegmentMode::Bridged,
            ipv4: true,
            ipv6: false,
            ipv4_prefix_length: Some(28),
            ipv6_prefix_length: None,
            dhcp_relay: Vec::new(),
            service_prefixes: Vec::new(),
        }
    }

    fn endpoint(segments: &[&str]) -> EndpointSpec {
        EndpointSpec {
            nico_endpoint_id: "endpoint".to_owned(),
            host: HostRef {
                nico_machine_id: "host".to_owned(),
                serial_number: "serial".to_owned(),
            },
            interface: InterfaceRef {
                name: "eth0".to_owned(),
                mac_address: MacAddress::new([0x00, 0x00, 0x5e, 0x00, 0x53, 0x01]),
            },
            attachments: segments
                .iter()
                .map(|segment| AttachmentSpec {
                    nico_segment_id: (*segment).to_owned(),
                    ..AttachmentSpec::default()
                })
                .collect(),
        }
    }

    fn change(request_id: &str, action: Action) -> Change {
        Change {
            request_id: request_id.to_owned(),
            action,
        }
    }

    fn attach(segment: &str) -> Action {
        Action::Attach {
            endpoint: "endpoint".to_owned(),
            segment: segment.to_owned(),
        }
    }

    // Paused time lets the realize delay and the suite's waits pass instantly. The delay makes
    // the suite meet objects that are still pending.
    #[tokio::test(start_paused = true)]
    async fn passes_conformance() {
        let fixture = Fixture::default();
        let provider = InMemoryNetworkProvider::new(InMemoryConfig {
            realize_delay: Duration::from_secs(5),
            ..conformance_config(&fixture)
        });
        verify_provider(&provider, &fixture).await;
    }

    #[tokio::test(start_paused = true)]
    async fn passes_conformance_without_optional_capabilities() {
        let fixture = Fixture::default();
        let provider = InMemoryNetworkProvider::new(InMemoryConfig {
            capabilities: Capabilities {
                contract_version: CONTRACT_VERSION.to_owned(),
                adapter: "in-memory".to_owned(),
                ipv4: true,
                bridged_segments: true,
                ..Capabilities::default()
            },
            ..conformance_config(&fixture)
        });
        verify_provider(&provider, &fixture).await;
    }

    // Invariants 1 and 7: each change carries the request that caused it, and a repeat of a
    // converged call changes nothing.
    #[tokio::test]
    async fn changes_carry_their_request_and_converged_repeats_change_nothing() {
        let provider = provider(Duration::ZERO);
        provider.ensure_vpc(&vpc(), "create-vpc").await.unwrap();
        provider
            .ensure_segment(&segment("s1"), "create-segment")
            .await
            .unwrap();
        provider
            .ensure_endpoint(&endpoint(&["s1"]), "attach")
            .await
            .unwrap();
        let changes = provider.changes();
        assert_eq!(
            changes,
            [
                change("create-vpc", Action::ApplyVpc("vpc".to_owned())),
                change("create-segment", Action::ApplySegment("s1".to_owned())),
                change("attach", attach("s1")),
            ]
        );

        provider.ensure_vpc(&vpc(), "repeat-vpc").await.unwrap();
        provider
            .ensure_segment(&segment("s1"), "repeat-segment")
            .await
            .unwrap();
        provider
            .ensure_endpoint(&endpoint(&["s1"]), "repeat-attach")
            .await
            .unwrap();
        assert_eq!(provider.changes(), changes);
    }

    // Invariant 6.
    #[tokio::test]
    async fn moving_an_endpoint_detaches_before_it_attaches() {
        let provider = provider(Duration::ZERO);
        provider.ensure_vpc(&vpc(), "create-vpc").await.unwrap();
        for id in ["s1", "s2"] {
            provider.ensure_segment(&segment(id), id).await.unwrap();
        }
        provider
            .ensure_endpoint(&endpoint(&["s1"]), "attach")
            .await
            .unwrap();
        provider
            .ensure_endpoint(&endpoint(&["s2"]), "move")
            .await
            .unwrap();
        let changes = provider.changes();
        let detach = Action::Detach {
            endpoint: "endpoint".to_owned(),
            segment: "s1".to_owned(),
        };
        assert_eq!(
            changes[changes.len() - 2..],
            [change("move", detach), change("move", attach("s2"))]
        );
    }

    // Invariant 3: the attach never reaches the fabric, and its address goes back to the segment.
    #[tokio::test(start_paused = true)]
    async fn a_superseded_attach_never_takes_effect() {
        let delay = Duration::from_secs(5);
        let provider = provider(delay);
        provider.ensure_vpc(&vpc(), "create-vpc").await.unwrap();
        provider
            .ensure_segment(&segment("s1"), "create-segment")
            .await
            .unwrap();
        tokio::time::advance(delay).await;
        let attached = provider
            .ensure_endpoint(&endpoint(&["s1"]), "attach")
            .await
            .unwrap();
        provider
            .ensure_endpoint(&endpoint(&[]), "isolate")
            .await
            .unwrap();
        tokio::time::advance(delay).await;

        let changes = provider.changes();
        assert!(
            !changes.iter().any(|change| change.request_id == "attach"),
            "{changes:?}"
        );
        let isolated = provider
            .get_endpoint(&ObjectRef {
                nico_id: "endpoint".to_owned(),
                handle: None,
            })
            .await
            .unwrap()
            .expect("the isolated endpoint is reported");
        assert_eq!(isolated.status.state, State::Ready);
        let reattached = provider
            .ensure_endpoint(&endpoint(&["s1"]), "reattach")
            .await
            .unwrap();
        assert_eq!(
            reattached.attachments[0].addresses[0].address,
            attached.attachments[0].addresses[0].address
        );
    }

    #[tokio::test]
    async fn a_segment_without_a_length_fits_a_small_pool() {
        let provider = InMemoryNetworkProvider::new(InMemoryConfig::new(
            "192.0.2.0/26".parse().expect("valid pool"),
            None,
        ));
        provider.ensure_vpc(&vpc(), "create-vpc").await.unwrap();
        let unsized_segment = SegmentSpec {
            ipv4_prefix_length: None,
            ..segment("s1")
        };
        provider
            .ensure_segment(&unsized_segment, "create-segment")
            .await
            .unwrap();
        let realized = provider
            .get_segment(&ObjectRef {
                nico_id: "s1".to_owned(),
                handle: None,
            })
            .await
            .unwrap()
            .expect("the segment is reported");
        assert_eq!(realized.prefixes[0].prefix.to_string(), "192.0.2.0/26");
    }

    // Invariant 6: the old attachment leaves the fabric before its replacement arrives, so the
    // replacement can use what the old one holds. Here the /27 pool has room for one /28 to
    // delegate.
    #[tokio::test]
    async fn a_replacement_can_use_what_its_removal_frees() {
        let provider = InMemoryNetworkProvider::new(InMemoryConfig::new(
            "192.0.2.0/27".parse().expect("valid pool"),
            None,
        ));
        provider.ensure_vpc(&vpc(), "create-vpc").await.unwrap();
        provider
            .ensure_segment(&segment("s1"), "create-segment")
            .await
            .unwrap();
        let mut spec = endpoint(&["s1"]);
        spec.attachments[0].ipv4_delegated_prefix_length = Some(28);
        provider.ensure_endpoint(&spec, "attach").await.unwrap();
        let object = ObjectRef {
            nico_id: "endpoint".to_owned(),
            handle: None,
        };
        let attached = provider
            .get_endpoint(&object)
            .await
            .unwrap()
            .expect("the endpoint is reported");

        // A /27 does not fit even with the /28 back, so the old attachment stays.
        let mut grown = spec.clone();
        grown.attachments[0].ipv4_delegated_prefix_length = Some(27);
        let refused = provider.ensure_endpoint(&grown, "grow").await;
        assert!(
            matches!(refused, Err(NetworkProviderError::Exhausted(_))),
            "{refused:?}"
        );
        assert_eq!(
            provider.get_endpoint(&object).await.unwrap(),
            Some(attached.clone())
        );

        spec.attachments[0].tagged = true;
        let replaced = provider.ensure_endpoint(&spec, "tag").await.unwrap();
        assert_eq!(
            replaced.attachments[0].delegated_prefixes,
            attached.attachments[0].delegated_prefixes
        );

        // The detach leaves what the replacement holds taken.
        let other = EndpointSpec {
            nico_endpoint_id: "other".to_owned(),
            ..spec
        };
        let refused = provider.ensure_endpoint(&other, "other").await;
        assert!(
            matches!(refused, Err(NetworkProviderError::Exhausted(_))),
            "{refused:?}"
        );
        assert_eq!(
            provider
                .get_endpoint(&object)
                .await
                .unwrap()
                .map(|ready| ready.status.state),
            Some(State::Ready)
        );
    }

    // A retried delete does not restart the detach it is waiting for.
    #[tokio::test(start_paused = true)]
    async fn a_retried_delete_still_completes() {
        let delay = Duration::from_secs(5);
        let provider = provider(delay);
        provider.ensure_vpc(&vpc(), "create-vpc").await.unwrap();
        provider
            .ensure_segment(&segment("s1"), "create-segment")
            .await
            .unwrap();
        tokio::time::advance(delay).await;
        provider
            .ensure_endpoint(&endpoint(&["s1"]), "attach")
            .await
            .unwrap();
        tokio::time::advance(delay).await;
        let object = ObjectRef {
            nico_id: "endpoint".to_owned(),
            handle: None,
        };
        for retry in 0..delay.as_secs() {
            provider
                .delete_endpoint(&object, &format!("delete-{retry}"))
                .await
                .unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(provider.get_endpoint(&object).await.unwrap(), None);
    }
}
