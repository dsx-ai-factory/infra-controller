// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Checks a [`NetworkProvider`] against the contract.
//!
//! [`verify_provider`] uses only the trait, so it runs against any implementation. A failed check
//! panics and names the invariant or status code it violates. For a capability the provider does
//! not declare, the suite checks that calls needing it are refused. Downstream writes and the
//! request ids on them (invariants 1, 2 and 7) are not visible through the contract, so they are
//! left to each provider's own tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::net::IpAddr;
use std::time::Duration;

use carbide_network_provider_api::CONTRACT_VERSION;
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use tokio::time::{sleep, timeout};
use tonic::{Code, Status};

use crate::{
    Allocation, AttachmentSpec, Capabilities, Endpoint, EndpointSpec, HostRef, InterfaceRef,
    NetworkProvider, NetworkProviderError, ObjectRef, ObjectStatus, Segment, SegmentMode,
    SegmentSpec, State, Vpc, VpcSpec,
};

const VPCS: [&str; 2] = ["conformance-vpc-a", "conformance-vpc-b"];
const SEGMENTS: [&str; 2] = ["conformance-segment-1", "conformance-segment-2"];
const ENDPOINTS: [&str; 3] = [
    "conformance-endpoint-1",
    "conformance-endpoint-2",
    "conformance-endpoint-unmappable",
];
// The NICo id of an object that does not exist.
const MISSING: &str = "conformance-missing";
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// The host interfaces and limits the suite uses on the provider. The suite's objects have NICo
/// ids that start with `conformance-`, which must not be in use on the provider.
#[derive(Debug, Clone)]
pub struct Fixture {
    /// Two host interfaces the provider can map, on different hosts.
    pub interfaces: [FixtureInterface; 2],
    /// A host interface the provider cannot map, or `None` for a provider that maps any.
    pub unmappable: Option<FixtureInterface>,
    /// IPv4 prefix length the suite asks for its segments, or `None` to let the provider choose.
    /// IPv6 prefixes are left to the provider. Delegated prefixes, when the provider declares
    /// them, are asked for at the length of the segment's own prefix.
    pub ipv4_prefix_length: Option<u8>,
    /// How many times the suite attaches an endpoint and isolates it again. More cycles than the
    /// segment's IPv4 prefix has addresses catches a provider that does not release them.
    pub attach_cycles: usize,
    /// The longest a change takes to be realized. The suite polls Get until then, and waits this
    /// long before checking that a superseded change never took effect.
    pub ready_timeout: Duration,
}

/// A host interface as NICo names it to the provider.
#[derive(Debug, Clone)]
pub struct FixtureInterface {
    /// The host.
    pub host: HostRef,
    /// The interface.
    pub interface: InterfaceRef,
}

impl Default for Fixture {
    /// Hosts with MAC addresses from the documentation range (RFC 7042), a /28 for IPv4 segments
    /// and as many attach cycles as a /28 has addresses.
    fn default() -> Self {
        let interface = |host: u8| FixtureInterface {
            host: HostRef {
                nico_machine_id: format!("conformance-host-{host}"),
                serial_number: format!("CONFORMANCE{host}"),
            },
            interface: InterfaceRef {
                name: "eth0".to_owned(),
                mac_address: MacAddress::new([0x00, 0x00, 0x5e, 0x00, 0x53, host]),
            },
        };
        Self {
            interfaces: [interface(1), interface(2)],
            unmappable: Some(interface(3)),
            ipv4_prefix_length: Some(28),
            attach_cycles: 16,
            ready_timeout: Duration::from_secs(30),
        }
    }
}

/// Runs every check against `provider` and panics on the first violation. The suite starts and
/// ends by deleting its objects, so a run after a failed one starts clean.
pub async fn verify_provider(provider: &dyn NetworkProvider, fixture: &Fixture) {
    let capabilities = provider
        .get_capabilities()
        .await
        .expect("GetCapabilities failed");
    assert_eq!(
        compatibility(&capabilities.contract_version),
        compatibility(CONTRACT_VERSION),
        "contract version {} is not compatible with {CONTRACT_VERSION}",
        capabilities.contract_version
    );
    let mut run = Run {
        provider,
        fixture,
        capabilities,
        requests: 0,
        segments: Vec::new(),
    };
    // On a clean provider these delete objects that do not exist, which must succeed.
    run.delete_all().await;
    run.vpcs().await;
    run.segments().await;
    run.endpoints().await;
    run.attach_cycles().await;
    run.deletes().await;
}

// The parts of a version that must match: the major, and before 1.0 the minor too. `None` when
// it is not a full semantic version.
fn compatibility(version: &str) -> Option<(u64, Option<u64>)> {
    let version = semver::Version::parse(version).ok()?;
    Some((version.major, (version.major == 0).then_some(version.minor)))
}

struct Run<'a> {
    provider: &'a dyn NetworkProvider,
    fixture: &'a Fixture,
    capabilities: Capabilities,
    requests: usize,
    // The suite's segments once realized, in the order of `SEGMENTS`.
    segments: Vec<Segment>,
}

impl Run<'_> {
    /// EnsureVpc, and peering or its refusal.
    async fn vpcs(&mut self) {
        let [a, b] = VPCS.map(|id| VpcSpec {
            nico_vpc_id: id.to_owned(),
            tenant: "conformance".to_owned(),
            name: id.to_owned(),
            import_from: BTreeSet::new(),
        });
        let request = self.request_id();
        let nameless = VpcSpec {
            nico_vpc_id: String::new(),
            ..a.clone()
        };
        let result = self.provider.ensure_vpc(&nameless, &request).await;
        assert_refused(result, Code::InvalidArgument, "EnsureVpc without an id");

        self.ensure_vpc(&a).await;
        self.ensure_vpc(&b).await;
        let import = |vpc: &VpcSpec, from: &VpcSpec| VpcSpec {
            import_from: BTreeSet::from([from.nico_vpc_id.clone()]),
            ..vpc.clone()
        };
        if self.capabilities.peering {
            self.ensure_vpc(&import(&a, &b)).await;
            self.ensure_vpc(&import(&b, &a)).await;
            self.ensure_vpc(&a).await;
            self.ensure_vpc(&b).await;
        } else {
            let request = self.request_id();
            let result = self.provider.ensure_vpc(&import(&a, &b), &request).await;
            assert_refused(result, Code::Unimplemented, "EnsureVpc with import_from");
        }
    }

    /// EnsureSegment: refusals, the prefixes it allocates and an update that must keep them.
    async fn segments(&mut self) {
        let capabilities = self.capabilities.clone();
        // Documentation addresses (RFC 5737).
        let relay = vec![IpAddr::from([192, 0, 2, 67])];
        let template = SegmentSpec {
            nico_segment_id: SEGMENTS[0].to_owned(),
            nico_vpc_id: VPCS[0].to_owned(),
            mode: if capabilities.bridged_segments {
                SegmentMode::Bridged
            } else {
                SegmentMode::Routed
            },
            ipv4: capabilities.ipv4,
            ipv6: capabilities.ipv6,
            ipv4_prefix_length: self.fixture.ipv4_prefix_length,
            ipv6_prefix_length: None,
            dhcp_relay: Vec::new(),
            service_prefixes: vec!["198.51.100.0/24".parse().expect("valid prefix")],
        };
        let mut refusals = vec![
            (
                SegmentSpec {
                    nico_vpc_id: MISSING.to_owned(),
                    ..template.clone()
                },
                Code::NotFound,
                "EnsureSegment in a VPC that does not exist",
            ),
            (
                SegmentSpec {
                    ipv4: false,
                    ipv6: false,
                    ..template.clone()
                },
                Code::InvalidArgument,
                "EnsureSegment without an address family",
            ),
        ];
        if !capabilities.ipv6 {
            refusals.push((
                SegmentSpec {
                    ipv6: true,
                    ..template.clone()
                },
                Code::Unimplemented,
                "EnsureSegment with IPv6",
            ));
        }
        if !capabilities.routed_segments || !capabilities.bridged_segments {
            let mode = match template.mode {
                SegmentMode::Bridged => SegmentMode::Routed,
                SegmentMode::Routed => SegmentMode::Bridged,
            };
            refusals.push((
                SegmentSpec {
                    mode,
                    ..template.clone()
                },
                Code::Unimplemented,
                "EnsureSegment in an undeclared mode",
            ));
        }
        if !capabilities.dhcp_relay {
            refusals.push((
                SegmentSpec {
                    dhcp_relay: relay.clone(),
                    ..template.clone()
                },
                Code::Unimplemented,
                "EnsureSegment with dhcp_relay",
            ));
        }
        for (spec, code, call) in refusals {
            let request = self.request_id();
            let result = self.provider.ensure_segment(&spec, &request).await;
            assert_refused(result, code, call);
        }

        let specs = SEGMENTS.map(|id| SegmentSpec {
            nico_segment_id: id.to_owned(),
            dhcp_relay: if capabilities.dhcp_relay {
                relay.clone()
            } else {
                Vec::new()
            },
            ..template.clone()
        });
        for spec in &specs {
            let segment = self.ensure_segment(spec).await;
            self.segments.push(segment);
        }

        let updated = SegmentSpec {
            service_prefixes: vec!["203.0.113.0/24".parse().expect("valid prefix")],
            ..specs[0].clone()
        };
        let segment = self.ensure_segment(&updated).await;
        assert_eq!(
            segment.prefixes, self.segments[0].prefixes,
            "changing the service prefixes of {} changed its prefixes",
            SEGMENTS[0]
        );
        let moved = SegmentSpec {
            nico_vpc_id: VPCS[1].to_owned(),
            ..template.clone()
        };
        let request = self.request_id();
        let result = self.provider.ensure_segment(&moved, &request).await;
        assert_refused(
            result,
            Code::InvalidArgument,
            "EnsureSegment moving a segment to another VPC",
        );
        let in_b = self
            .provider
            .list_segments(Some(VPCS[1]))
            .await
            .expect("ListSegments failed");
        assert!(
            in_b.is_empty(),
            "ListSegments for {} reports segments of another VPC: {in_b:?}",
            VPCS[1]
        );
    }

    /// EnsureEndpoint: refusals, allocations, a move between segments, isolation and
    /// supersession.
    async fn endpoints(&mut self) {
        let fixture = self.fixture;
        let [s1, s2] = [self.segments[0].clone(), self.segments[1].clone()];
        let [first, second] = &fixture.interfaces;
        let plain = |segment: &Segment| AttachmentSpec {
            nico_segment_id: segment.nico_segment_id.clone(),
            ..AttachmentSpec::default()
        };

        let missing = AttachmentSpec {
            nico_segment_id: MISSING.to_owned(),
            ..AttachmentSpec::default()
        };
        let mut refusals = vec![
            (
                endpoint(ENDPOINTS[0], first, vec![missing]),
                Code::NotFound,
                "EnsureEndpoint on a segment that does not exist",
            ),
            (
                endpoint(ENDPOINTS[0], first, vec![plain(&s1), plain(&s2)]),
                Code::InvalidArgument,
                "EnsureEndpoint with two untagged attachments",
            ),
        ];
        if !self.capabilities.tagged_attachments {
            let tagged = AttachmentSpec {
                tagged: true,
                ..plain(&s1)
            };
            refusals.push((
                endpoint(ENDPOINTS[0], first, vec![tagged]),
                Code::Unimplemented,
                "EnsureEndpoint with a tagged attachment",
            ));
        }
        if !self.capabilities.delegated_prefixes {
            let delegating = AttachmentSpec {
                ipv4_delegated_prefix_length: Some(32),
                ..plain(&s1)
            };
            refusals.push((
                endpoint(ENDPOINTS[0], first, vec![delegating]),
                Code::Unimplemented,
                "EnsureEndpoint with a delegated prefix",
            ));
        }
        if let Some(unmappable) = &fixture.unmappable {
            refusals.push((
                endpoint(ENDPOINTS[2], unmappable, vec![plain(&s1)]),
                Code::FailedPrecondition,
                "EnsureEndpoint for an interface the provider cannot map",
            ));
        }
        for (spec, code, call) in refusals {
            let request = self.request_id();
            let result = self.provider.ensure_endpoint(&spec, &request).await;
            assert_refused(result, code, call);
        }
        if let Some(unmappable) = &fixture.unmappable {
            // Invariant 6: isolating is never refused, even for an interface the provider cannot
            // map.
            self.ensure_endpoint(&endpoint(ENDPOINTS[2], unmappable, Vec::new()))
                .await;
        }

        let on_s1 = self
            .ensure_endpoint(&endpoint(ENDPOINTS[0], first, vec![self.attachment(&s1)]))
            .await;
        let mut second_attachments = vec![plain(&s1)];
        if self.capabilities.tagged_attachments {
            second_attachments.push(AttachmentSpec {
                tagged: true,
                ..plain(&s2)
            });
        }
        let other = self
            .ensure_endpoint(&endpoint(ENDPOINTS[1], second, second_attachments))
            .await;
        let addresses = |endpoint: &Endpoint| -> BTreeSet<IpAddr> {
            endpoint
                .attachments
                .iter()
                .flat_map(|attachment| &attachment.addresses)
                .map(|allocation| allocation.address)
                .collect()
        };
        assert!(
            addresses(&on_s1).is_disjoint(&addresses(&other)),
            "invariant 5: {} and {} were allocated the same address",
            ENDPOINTS[0],
            ENDPOINTS[1]
        );

        // A move from one segment to another, then isolation. `ensure_endpoint` checks that each
        // removal takes effect before the addition (invariant 6).
        self.ensure_endpoint(&endpoint(ENDPOINTS[0], first, vec![self.attachment(&s2)]))
            .await;
        self.ensure_endpoint(&endpoint(ENDPOINTS[0], first, Vec::new()))
            .await;

        // Invariant 3: an attach superseded by an isolation before it is realized never takes
        // effect.
        let request = self.request_id();
        self.provider
            .ensure_endpoint(&endpoint(ENDPOINTS[0], first, vec![plain(&s1)]), &request)
            .await
            .expect("EnsureEndpoint failed");
        self.ensure_endpoint(&endpoint(ENDPOINTS[0], first, Vec::new()))
            .await;
        sleep(fixture.ready_timeout).await;
        let isolated = self
            .provider
            .get_endpoint(&reference(ENDPOINTS[0]))
            .await
            .expect("GetEndpoint failed")
            .expect("GetEndpoint does not report an isolated endpoint");
        assert!(
            isolated.attachments.is_empty() && !self.lists(&s1.nico_segment_id, ENDPOINTS[0]).await,
            "invariant 3: a superseded attach of {} to {} took effect after the isolation",
            ENDPOINTS[0],
            s1.nico_segment_id
        );
    }

    /// Invariant 5: attaching and isolating more times than the segment has addresses works only
    /// if isolation releases them.
    async fn attach_cycles(&mut self) {
        let first = &self.fixture.interfaces[0];
        let attached = endpoint(
            ENDPOINTS[0],
            first,
            vec![self.attachment(&self.segments[0])],
        );
        let isolated = endpoint(ENDPOINTS[0], first, Vec::new());
        for _ in 0..self.fixture.attach_cycles {
            self.ensure_endpoint(&attached).await;
            self.ensure_endpoint(&isolated).await;
        }
    }

    /// Deletes are refused while children exist and succeed after, also for objects that are
    /// already gone.
    async fn deletes(&mut self) {
        let request = self.request_id();
        let result = self
            .provider
            .delete_segment(&reference(SEGMENTS[0]), &request)
            .await;
        assert_refused(
            result,
            Code::FailedPrecondition,
            "DeleteSegment while an endpoint is attached",
        );
        let request = self.request_id();
        let result = self
            .provider
            .delete_vpc(&reference(VPCS[0]), &request)
            .await;
        assert_refused(
            result,
            Code::FailedPrecondition,
            "DeleteVpc while it has segments",
        );
        self.delete_all().await;
        self.delete_all().await;
    }

    // Deletes the suite's objects, children first, and waits until each is gone from Get and List.
    async fn delete_all(&mut self) {
        for id in ENDPOINTS {
            let request = self.request_id();
            let object = reference(id);
            self.provider
                .delete_endpoint(&object, &request)
                .await
                .expect("DeleteEndpoint failed");
            self.wait(&format!("endpoint {id} to be gone"), async || {
                let endpoint = self.provider.get_endpoint(&object).await;
                endpoint
                    .expect("GetEndpoint failed")
                    .is_none()
                    .then_some(())
            })
            .await;
            let listed = self.provider.list_endpoints(None).await;
            assert!(
                !listed
                    .expect("ListEndpoints failed")
                    .iter()
                    .any(|endpoint| endpoint.nico_endpoint_id == id),
                "ListEndpoints reports {id} after it is gone"
            );
        }
        for id in SEGMENTS {
            let request = self.request_id();
            let object = reference(id);
            self.provider
                .delete_segment(&object, &request)
                .await
                .expect("DeleteSegment failed");
            self.wait(&format!("segment {id} to be gone"), async || {
                let segment = self.provider.get_segment(&object).await;
                segment.expect("GetSegment failed").is_none().then_some(())
            })
            .await;
            let listed = self.provider.list_segments(None).await;
            assert!(
                !listed
                    .expect("ListSegments failed")
                    .iter()
                    .any(|segment| segment.nico_segment_id == id),
                "ListSegments reports {id} after it is gone"
            );
        }
        for id in VPCS {
            let request = self.request_id();
            let object = reference(id);
            self.provider
                .delete_vpc(&object, &request)
                .await
                .expect("DeleteVpc failed");
            self.wait(&format!("VPC {id} to be gone"), async || {
                let vpc = self.provider.get_vpc(&object).await;
                vpc.expect("GetVpc failed").is_none().then_some(())
            })
            .await;
            let listed = self.provider.list_vpcs().await;
            assert!(
                !listed
                    .expect("ListVpcs failed")
                    .iter()
                    .any(|vpc| vpc.nico_vpc_id == id),
                "ListVpcs reports {id} after it is gone"
            );
        }
    }

    // Ensures the VPC and waits until it is ready. Get, List and a repeat of the call must then
    // all report the same VPC.
    async fn ensure_vpc(&mut self, spec: &VpcSpec) -> Vpc {
        let id = &spec.nico_vpc_id;
        let request = self.request_id();
        let first = self
            .provider
            .ensure_vpc(spec, &request)
            .await
            .expect("EnsureVpc failed");
        let object = ObjectRef {
            nico_id: id.clone(),
            handle: Some(first.handle.clone()),
        };
        let ready = self
            .wait(&format!("VPC {id} to be ready"), async || {
                let vpc = self.provider.get_vpc(&object).await.expect("GetVpc failed");
                let vpc = vpc.unwrap_or_else(|| {
                    panic!("invariant 4: GetVpc does not report {id} after EnsureVpc")
                });
                is_ready(&format!("VPC {id}"), &vpc.status).then_some(vpc)
            })
            .await;
        let request = self.request_id();
        let repeated = self
            .provider
            .ensure_vpc(spec, &request)
            .await
            .expect("repeated EnsureVpc failed");
        assert_eq!(
            first.handle, ready.handle,
            "EnsureVpc and GetVpc disagree on the handle of {id}"
        );
        assert_eq!(
            repeated, ready,
            "invariant 1: repeating EnsureVpc for the converged {id} changed it"
        );
        let listed = self.provider.list_vpcs().await.expect("ListVpcs failed");
        assert!(
            listed.contains(&ready),
            "ListVpcs does not report {ready:?}"
        );
        ready
    }

    // Ensures the segment and waits until it is ready, then checks its prefixes. Get, List and a
    // repeat of the call must all report the same segment.
    async fn ensure_segment(&mut self, spec: &SegmentSpec) -> Segment {
        let id = &spec.nico_segment_id;
        let request = self.request_id();
        let first = self
            .provider
            .ensure_segment(spec, &request)
            .await
            .expect("EnsureSegment failed");
        let object = ObjectRef {
            nico_id: id.clone(),
            handle: Some(first.handle.clone()),
        };
        let ready = self
            .wait(&format!("segment {id} to be ready"), async || {
                let segment = self
                    .provider
                    .get_segment(&object)
                    .await
                    .expect("GetSegment failed");
                let segment = segment.unwrap_or_else(|| {
                    panic!("invariant 4: GetSegment does not report {id} after EnsureSegment")
                });
                is_ready(&format!("segment {id}"), &segment.status).then_some(segment)
            })
            .await;
        let request = self.request_id();
        let repeated = self
            .provider
            .ensure_segment(spec, &request)
            .await
            .expect("repeated EnsureSegment failed");
        assert_eq!(
            first.handle, ready.handle,
            "EnsureSegment and GetSegment disagree on the handle of {id}"
        );
        assert_eq!(
            repeated, ready,
            "invariant 1: repeating EnsureSegment for the converged {id} changed it"
        );
        let listed = self
            .provider
            .list_segments(Some(&spec.nico_vpc_id))
            .await
            .expect("ListSegments failed");
        assert!(
            listed.contains(&ready),
            "ListSegments for {} does not report {ready:?}",
            spec.nico_vpc_id
        );

        for (ipv4, wanted) in [(true, spec.ipv4), (false, spec.ipv6)] {
            let count = ready
                .prefixes
                .iter()
                .filter(|prefix| prefix.prefix.is_ipv4() == ipv4)
                .count();
            assert_eq!(
                count,
                usize::from(wanted),
                "segment {id} must have one prefix per family it asks for: {:?}",
                ready.prefixes
            );
        }
        for prefix in &ready.prefixes {
            assert!(
                prefix.prefix.contains(prefix.gateway) && prefix.gateway != prefix.prefix.network(),
                "the gateway {} of segment {id} is not a host of {}",
                prefix.gateway,
                prefix.prefix
            );
            if let Some(length) = spec.ipv4_prefix_length
                && prefix.prefix.is_ipv4()
            {
                assert_eq!(
                    prefix.prefix.prefix(),
                    length,
                    "segment {id} did not get the /{length} it asked for"
                );
            }
        }
        ready
    }

    // Ensures the endpoint and waits until it is ready, checking its allocations, that a repeat
    // returns the same ones, that removed attachments are gone before added ones are ready, and
    // that Get, List and a repeat of the call all report the same endpoint.
    async fn ensure_endpoint(&mut self, spec: &EndpointSpec) -> Endpoint {
        let id = spec.nico_endpoint_id.as_str();
        let object = reference(id);
        let before = self
            .provider
            .get_endpoint(&object)
            .await
            .expect("GetEndpoint failed");
        let held: BTreeSet<&str> = before
            .iter()
            .flat_map(|endpoint| &endpoint.attachments)
            .map(|attachment| attachment.nico_segment_id.as_str())
            .collect();
        let wanted: BTreeSet<&str> = spec
            .attachments
            .iter()
            .map(|attachment| attachment.nico_segment_id.as_str())
            .collect();
        let removed: Vec<&str> = held.difference(&wanted).copied().collect();
        let added: BTreeSet<&str> = wanted.difference(&held).copied().collect();

        let request = self.request_id();
        let first = self
            .provider
            .ensure_endpoint(spec, &request)
            .await
            .expect("EnsureEndpoint failed");
        self.check_allocations(spec, &first);
        let request = self.request_id();
        let retried = self
            .provider
            .ensure_endpoint(spec, &request)
            .await
            .expect("repeated EnsureEndpoint failed");
        assert_eq!(
            (&retried.handle, holdings(&retried)),
            (&first.handle, holdings(&first)),
            "invariant 5: retrying EnsureEndpoint for {id} changed its handle or allocations"
        );

        let ready = self
            .wait(&format!("endpoint {id} to be ready"), async || {
                let endpoint = self
                    .provider
                    .get_endpoint(&object)
                    .await
                    .expect("GetEndpoint failed");
                let endpoint = endpoint.unwrap_or_else(|| {
                    panic!("invariant 4: GetEndpoint does not report {id} after EnsureEndpoint")
                });
                let addition_ready = endpoint.attachments.iter().any(|attachment| {
                    added.contains(attachment.nico_segment_id.as_str())
                        && attachment.status.state == State::Ready
                });
                if addition_ready {
                    for segment in &removed {
                        assert!(
                            !self.lists(segment, id).await,
                            "invariant 6: an added attachment of {id} is ready while its \
                             removed one to {segment} is still on the fabric"
                        );
                    }
                }
                is_ready(&format!("endpoint {id}"), &endpoint.status).then_some(endpoint)
            })
            .await;
        assert_eq!(
            holdings(&ready),
            holdings(&first),
            "invariant 5: the allocations of {id} changed while it was realized"
        );
        let request = self.request_id();
        let repeated = self
            .provider
            .ensure_endpoint(spec, &request)
            .await
            .expect("repeated EnsureEndpoint failed");
        assert_eq!(
            repeated, ready,
            "invariant 1: repeating EnsureEndpoint for the converged {id} changed it"
        );
        for segment in &removed {
            assert!(
                !self.lists(segment, id).await,
                "invariant 6: {id} still reaches {segment} after its attachment was removed"
            );
        }
        for segment in &wanted {
            assert!(
                self.lists(segment, id).await,
                "ListEndpoints for {segment} does not report {id}"
            );
        }
        let listed = self
            .provider
            .list_endpoints(None)
            .await
            .expect("ListEndpoints failed");
        assert!(
            listed.contains(&ready),
            "ListEndpoints does not report {ready:?}"
        );
        ready
    }

    // Checks each attachment of `endpoint` against its spec and its segment's prefixes.
    fn check_allocations(&self, spec: &EndpointSpec, endpoint: &Endpoint) {
        let id = &spec.nico_endpoint_id;
        assert_eq!(
            endpoint.attachments.len(),
            spec.attachments.len(),
            "EnsureEndpoint for {id} must return one attachment per attachment of the spec"
        );
        let mut vlans = BTreeSet::new();
        for wanted in &spec.attachments {
            let segment_id = &wanted.nico_segment_id;
            let attachment = endpoint
                .attachments
                .iter()
                .find(|attachment| attachment.nico_segment_id == *segment_id)
                .unwrap_or_else(|| {
                    panic!("EnsureEndpoint for {id} omits the attachment to {segment_id}")
                });
            let segment = self
                .segments
                .iter()
                .find(|segment| segment.nico_segment_id == *segment_id)
                .expect("the suite attaches only to its own segments");
            // Each prefix is one family, and the attachment needs exactly one address in each.
            for prefix in &segment.prefixes {
                let held = attachment
                    .addresses
                    .iter()
                    .filter(|allocation| prefix.prefix.contains(allocation.address))
                    .count();
                assert_eq!(
                    held, 1,
                    "{id} must hold one address in each prefix of {segment_id}, but holds {held} \
                     in {}",
                    prefix.prefix
                );
            }
            for allocation in &attachment.addresses {
                let prefix = segment
                    .prefixes
                    .iter()
                    .find(|prefix| prefix.prefix.contains(allocation.address))
                    .unwrap_or_else(|| {
                        panic!(
                            "{} allocated to {id} is outside segment {segment_id}",
                            allocation.address
                        )
                    });
                assert!(
                    allocation.address != prefix.gateway
                        && allocation.gateway == prefix.gateway
                        && allocation.prefix_length == prefix.prefix.prefix(),
                    "allocation {allocation:?} of {id} does not fit {prefix:?} of {segment_id}"
                );
            }
            match attachment.vlan {
                Some(vlan) => assert!(
                    wanted.tagged && vlans.insert(vlan),
                    "{id} carries VLAN {vlan} on an untagged attachment or twice"
                ),
                None => assert!(
                    !wanted.tagged,
                    "the tagged attachment of {id} to {segment_id} has no VLAN"
                ),
            }
            let delegated = |ipv4: bool| -> Vec<u8> {
                attachment
                    .delegated_prefixes
                    .iter()
                    .filter(|prefix| prefix.is_ipv4() == ipv4)
                    .map(IpNetwork::prefix)
                    .collect()
            };
            assert_eq!(
                (delegated(true), delegated(false)),
                (
                    Vec::from_iter(wanted.ipv4_delegated_prefix_length),
                    Vec::from_iter(wanted.ipv6_delegated_prefix_length)
                ),
                "the delegated prefixes of {id} on {segment_id} are not the ones asked for"
            );
        }
    }

    // An attachment to `segment` that asks for a delegated prefix in each of its families, as long
    // as the segment's own, when the provider declares delegated prefixes.
    fn attachment(&self, segment: &Segment) -> AttachmentSpec {
        let delegated = |ipv4: bool| {
            segment
                .prefixes
                .iter()
                .find(|prefix| prefix.prefix.is_ipv4() == ipv4)
                .map(|prefix| prefix.prefix.prefix())
                .filter(|_| self.capabilities.delegated_prefixes)
        };
        AttachmentSpec {
            nico_segment_id: segment.nico_segment_id.clone(),
            tagged: false,
            ipv4_delegated_prefix_length: delegated(true),
            ipv6_delegated_prefix_length: delegated(false),
        }
    }

    // Whether ListEndpoints for `segment` reports the endpoint `id`.
    async fn lists(&self, segment: &str, id: &str) -> bool {
        let endpoints = self
            .provider
            .list_endpoints(Some(segment))
            .await
            .expect("ListEndpoints failed");
        endpoints
            .iter()
            .any(|endpoint| endpoint.nico_endpoint_id == id)
    }

    // Polls until `poll` returns a value, at most for the fixture's ready timeout. The timeout
    // covers the calls inside `poll` too, so a provider that never answers fails the suite.
    async fn wait<T>(&self, what: &str, mut poll: impl AsyncFnMut() -> Option<T>) -> T {
        let polled = timeout(self.fixture.ready_timeout, async {
            loop {
                if let Some(value) = poll().await {
                    return value;
                }
                sleep(POLL_INTERVAL).await;
            }
        })
        .await;
        polled.unwrap_or_else(|_| {
            panic!(
                "timed out after {:?} waiting for {what}",
                self.fixture.ready_timeout
            )
        })
    }

    fn request_id(&mut self) -> String {
        self.requests += 1;
        format!("conformance-{}", self.requests)
    }
}

fn endpoint(id: &str, on: &FixtureInterface, attachments: Vec<AttachmentSpec>) -> EndpointSpec {
    EndpointSpec {
        nico_endpoint_id: id.to_owned(),
        host: on.host.clone(),
        interface: on.interface.clone(),
        attachments,
    }
}

fn reference(id: &str) -> ObjectRef {
    ObjectRef {
        nico_id: id.to_owned(),
        handle: None,
    }
}

// The VLAN tag, addresses and delegated prefixes of an attachment.
type Holding<'a> = (Option<u16>, &'a [Allocation], &'a [IpNetwork]);

// What an endpoint's attachments hold, which stays the same until they are removed (invariant 5).
fn holdings(endpoint: &Endpoint) -> BTreeMap<&str, Holding<'_>> {
    endpoint
        .attachments
        .iter()
        .map(|attachment| {
            (
                attachment.nico_segment_id.as_str(),
                (
                    attachment.vlan,
                    attachment.addresses.as_slice(),
                    attachment.delegated_prefixes.as_slice(),
                ),
            )
        })
        .collect()
}

// Whether the object is realized. The suite's objects are all realizable, so ERROR fails it.
fn is_ready(what: &str, status: &ObjectStatus) -> bool {
    assert_ne!(
        status.state,
        State::Error,
        "the provider gave up on {what}: {}",
        status.message
    );
    status.state == State::Ready
}

#[track_caller]
fn assert_refused<T: Debug>(result: Result<T, NetworkProviderError>, expected: Code, call: &str) {
    match result {
        Ok(value) => panic!("{call} must be refused with {expected:?}, but returned {value:?}"),
        Err(error) => {
            let message = error.to_string();
            assert_eq!(
                Status::from(error).code(),
                expected,
                "{call} must be refused with {expected:?}, got {message}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attachment, InMemoryConfig, InMemoryNetworkProvider, SegmentPrefix};

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "contract version 0.1 is not compatible")]
    async fn a_version_without_a_patch_fails() {
        let mut config = InMemoryConfig::new("192.0.2.0/24".parse().expect("valid pool"), None);
        config.capabilities.contract_version = "0.1".to_owned();
        verify_provider(&InMemoryNetworkProvider::new(config), &Fixture::default()).await;
    }

    // Two IPv4 addresses on a dual-stack segment match its count of prefixes but leave IPv6
    // without one.
    #[test]
    #[should_panic(expected = "must hold one address in each prefix")]
    fn an_attachment_needs_an_address_in_each_prefix() {
        let provider = InMemoryNetworkProvider::new(InMemoryConfig::new(
            "192.0.2.0/24".parse().expect("valid pool"),
            None,
        ));
        let fixture = Fixture::default();
        let ready = ObjectStatus {
            state: State::Ready,
            message: String::new(),
        };
        let run = Run {
            provider: &provider,
            fixture: &fixture,
            capabilities: Capabilities::default(),
            requests: 0,
            segments: vec![Segment {
                nico_segment_id: SEGMENTS[0].to_owned(),
                nico_vpc_id: VPCS[0].to_owned(),
                handle: "segment".to_owned(),
                status: ready.clone(),
                prefixes: vec![
                    SegmentPrefix {
                        prefix: "192.0.2.0/28".parse().expect("valid prefix"),
                        gateway: "192.0.2.1".parse().expect("valid address"),
                    },
                    SegmentPrefix {
                        prefix: "2001:db8::/64".parse().expect("valid prefix"),
                        gateway: "2001:db8::1".parse().expect("valid address"),
                    },
                ],
            }],
        };
        let allocation = |address: &str| Allocation {
            address: address.parse().expect("valid address"),
            prefix_length: 28,
            gateway: "192.0.2.1".parse().expect("valid address"),
            handle: address.to_owned(),
        };
        let attachment = AttachmentSpec {
            nico_segment_id: SEGMENTS[0].to_owned(),
            ..AttachmentSpec::default()
        };
        let spec = endpoint(ENDPOINTS[0], &fixture.interfaces[0], vec![attachment]);
        let attached = Endpoint {
            nico_endpoint_id: ENDPOINTS[0].to_owned(),
            handle: "endpoint".to_owned(),
            status: ready.clone(),
            attachments: vec![Attachment {
                nico_segment_id: SEGMENTS[0].to_owned(),
                status: ready,
                vlan: None,
                addresses: vec![allocation("192.0.2.2"), allocation("192.0.2.3")],
                delegated_prefixes: Vec::new(),
            }],
        };
        run.check_allocations(&spec, &attached);
    }

    // A call that answers after the deadline stands in for one that never does, so this fails
    // rather than hangs when the wait does not bound it.
    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "waiting for endpoint conformance-endpoint-1 to be ready")]
    async fn a_poll_slower_than_the_deadline_times_out() {
        let provider = InMemoryNetworkProvider::new(InMemoryConfig::new(
            "192.0.2.0/24".parse().expect("valid pool"),
            None,
        ));
        let fixture = Fixture::default();
        let run = Run {
            provider: &provider,
            fixture: &fixture,
            capabilities: Capabilities::default(),
            requests: 0,
            segments: Vec::new(),
        };
        run.wait("endpoint conformance-endpoint-1 to be ready", async || {
            sleep(fixture.ready_timeout * 2).await;
            Some(())
        })
        .await;
    }
}
