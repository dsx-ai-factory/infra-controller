# Deploy DHCPv6

Use this guide to enable NICo's opt-in Dynamic Host Configuration Protocol for IPv6 (DHCPv6) service. Prepare the managed network, enable the DHCPv6 workload, and verify address allocation through the site's relay. If you also need to boot hosts over IPv6, complete [Embedded iPXE Boot Over IPv6](#embedded-ipxe-boot-over-ipv6).

The Core chart runs Kea DHCPv4 in `nico-dhcp` and, when enabled, Kea DHCPv6 in `nico-dhcp6`. The Deployments have separate pods, selectors, configuration, Services, probes, and rollouts. Both use the same image, hook library, ServiceAccount, client certificate, and application programming interface (API) identity. Both hooks call the same API through gRPC with mutual Transport Layer Security (mTLS). API role-based access control (RBAC) continues to apply.

## Kea Runtime Compatibility

Use the NICo hook and patched Kea runtime built from the same repository
revision. The build and runtime images use the ISC Kea 3.0 LTS packages pinned in
[`kea.version`](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/docker/kea.version).
[`build-kea.sh`](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/docker/build-kea.sh)
verifies the release source checksum and rebuilds the allocation and CSV utility libraries with
[`kea-lease6-replacement.patch`](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/docker/kea-lease6-replacement.patch).
It preserves the other ISC package libraries and files. The patch provides safe
lease replacement, existing-lease validation, reclamation refusal, and correct
memfile pool accounting after restart.

The DHCPv6 hook checks `nico_kea_lease6_handoff_contract` at startup. Stock Kea
and an older NICo patch lack that contract and fail with
`NICo DHCPv6 requires patched Kea`. The package version alone does not establish
compatibility. Reinstalling the stock libraries prevents DHCPv6 startup;
rebuild and redeploy the matching NICo image. DHCPv4 does not require this DHCPv6
contract. No chart value or lease-file schema change is required by the handoff.

The repository build images, DevSpace, Tilt, and native Ubuntu preparation all
install the patched package. Native preparation builds against its host
distribution; do not copy a Debian library into Ubuntu. Manual package-manager
installation alone does not apply the patch. For DHCP tests, use the repository
build image or rerun
[`prepare-ubuntu-host-for-dev.sh`](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/deployment/devspace/prepare-ubuntu-host-for-dev.sh).

## Network and Identity Requirements

Before enabling the DHCPv6 workload, review the following requirements:

- The DHCPv6 pod needs a routable IPv6 address on its listening interface and reachability to the API. An IPv6 Service alone does not assign an IPv6 address to a pod. Configure the cluster's Container Network Interface (CNI) plugin and eligible nodes accordingly.
- Supply a site-unique, stable server identifier consisting of exactly 12 hexadecimal digits. Keep it unchanged across pod replacements and upgrades. Kea advertises a DHCP unique identifier (DUID) based on a link-layer address (DUID-LL), with Ethernet hardware type and this identifier. It does not generate or persist a pod-local identity.
- Point IPv4 relays to the IPv4-only DHCP Service on UDP 67. Point IPv6 relays to the separate IPv6-only DHCP Service on UDP 547. A MetalLB deployment needs a distinct IPv6 virtual IP address (VIP) from an IPv6 address pool and a working route from the relay to that VIP.
- Configure relays to supply option 79, defined in [RFC 6939: Client Link-Layer Address Option in DHCPv6](https://www.rfc-editor.org/rfc/rfc6939), when clients whose DUID has no Ethernet media access control (MAC) address need a machine-associated lease. These include enterprise-number DUIDs (DUID-EN) and universally unique identifier DUIDs (DUID-UUID).
- [Prepare the managed network](#prepare-the-managed-network) with an IPv6 prefix before enabling DHCPv6. An explicit relay link-address selector is optional.
- DHCPv6 runs one replica with a `Recreate` rollout. The chart's `replicas` value controls DHCPv4 only and defaults to one. Enabling DHCPv6 does not restrict that setting. Leases use pod-local memfiles. Durable lease storage and active-writer coordination remain outside this deployment's supported scope.

NICo accepts option 79 only from relay metadata, with Ethernet hardware type 1 and exactly six MAC bytes. That MAC takes precedence over a DUID-LL or DUID-LLT (link-layer address plus time) MAC. Mismatches produce a warning. If the relay supplies no usable option 79, NICo falls back to the Ethernet MAC in DUID-LL or DUID-LLT. By default, requests without either MAC source are dropped (`no_mac_no_option79`). A missing or malformed client DUID is rejected even when option 79 is usable.

The relay path supports one Relay-Forward envelope with hop count zero. Nested relay envelopes or a nonzero hop count are rejected before API discovery (`nested_relay`).

Startup selects the first global-scope IPv6 address on the configured pod interface and binds Kea to that address explicitly. Use an interface with one routable pod IPv6 address. A missing address stops startup. Startup and readiness probes also require a bound IPv6 UDP 547 socket. Readiness checks the hook endpoint, and liveness checks the metrics HTTP server. These probes do not prove off-host routing or API allocation. Validate those with a representative client through the actual relay.

The IPv6 LoadBalancer Service uses `externalTrafficPolicy: Local` to preserve relay source addresses and ports. Route or advertise its VIP only through nodes with a ready DHCPv6 pod. With one replica, only its node can serve external requests. Any upstream load balancer must also preserve the relay's source address and UDP port. Source network address translation (NAT) that changes UDP 547 can prevent Kea's reply from returning to the relay.

### DUID-only leases

To serve stateful clients whose DUID has no Ethernet MAC on a relay that omits option 79, set `dhcp.v6DuidLeases: true` in the `nico-dhcp` chart and deploy the DHCPv6 workload. The default `false` drops these packets before contacting Core. List the permitted network segment names in the Core site configuration and restart Core. An empty list (the default) disables allocation. For example, a site with a dynamic segment named `ADMIN` can set the following top-level TOML field.

```toml
dhcpv6_duid_lease_segments = ["ADMIN"]
```

Core accepts a valid DUID without an Ethernet MAC, including DUID-EN and DUID-UUID, with one IA_NA from a single relay. With the fallback enabled and no MAC in the DUID, an empty relay option 79 increments the `invalid_packet` drop reason. A nonempty unusable relay option 79 or a client-supplied option 79 makes the request ineligible and increments `no_mac_no_option79`. For eligible requests, the relay link-address must identify one dynamic admin or underlay segment and one IPv6 allocation prefix. An exact configured link-address takes precedence over prefix containment. Core allocates from its existing host address pool and stores the segment, DUID and IAID. Retransmissions and renewals consult Core. A second relay that resolves to the same segment and prefix can renew the same lease. A boot stage that changes its DUID or IAID can receive another address. Clients with a usable Ethernet identity follow the normal machine-interface path.

Clients that present the same DUID and IAID on one segment share the same allocation identity. A client that repeatedly changes identity can exhaust the pool that machine interfaces also use. Enable this mode only on trusted links. When Kea already holds the same DUID and IAID against a different Core address, it refuses the conflicting exchange to protect the existing lease.

A DUID-only lease provides network access. Machine-specific PXE, managed DNS and interface inventory require a machine-associated address. Keep option 79 enabled where those services depend on it.

A plain SOLICIT holds an offer for two minutes. A committed request or renewal protects the address for two hours plus two minutes for exchange processing. The chart uses a 7,200-second valid lifetime. When the fallback is enabled, custom Kea configurations must set `valid-lifetime` and any `max-valid-lifetime` to at most 7,200 seconds across global, shared-network, subnet and client-class settings. Kea rejects a configuration that exceeds this limit at startup or reload.

After expiry, dynamic allocation, explicit assignment and MAC reservation can reuse the address even if the mode has been disabled. RELEASE and DECLINE check the live binding with Core before changing Kea’s lease. They leave the Core hold and its expiration intact. After a DECLINE, Kea withholds the address during its decline probation period. A client retrying with the same DUID and IAID can receive that address again after probation if the conflict persists.

To retire an active hold, disconnect the client or remove the segment from the Core allowlist and restart Core. Use the stored expiration to determine when the address can be reassigned. Deleting the segment stops new holds and renewals. The segment stays in drain until its last live hold expires. Upgrade all Core replicas before enabling the mode. When Core refuses a disabled segment or an unusable binding with `FailedPrecondition`, the hook increments the DHCPv6 drop reason `duid_lease_refused` and logs the relay link and Core’s reason.

Live DUID-only holds reduce the segment’s free address count. The IP finder, underlay IPAM interface list and its **Allocated IPs** count omit these holds because they have no machine interface. To inspect a DUID-only hold for a specific address, query Core's database with read-only access.

```sql
SELECT ns.name, mia.iaid, mia.duid_expires_at
FROM machine_interface_addresses AS mia
JOIN network_segments AS ns ON ns.id = mia.duid_segment_id
WHERE mia.address = '2001:db8::10'::inet
  AND mia.duid_expires_at > statement_timestamp();
```

## Prepare the Managed Network

Use the [existing BMC underlay procedure](#add-ipv6-to-an-existing-bmc-underlay) to add IPv6 to an IPv4 out-of-band network. For a new segment, use a site TOML declaration instead.

Core uses TOML to seed segments, not to update them. Leave the original declaration unchanged after an API addition: a restart preserves the added prefix. If a declaration differs from its stored seed snapshot, Core reports configuration drift (`carbide_config_drift_total`) rather than applying the change. For an older segment without a snapshot, Core can record the declaration without changing the segment when the name matches exactly one segment and Core can select a forward DNS domain.

### Create a Segment From TOML

For a new segment, add the following definition to the existing TOML in `nico-api.siteConfig.nicoApiSiteConfig`. Retain the rest of the site's TOML. A Helm string override replaces the entire value. Replace the segment name and addresses with unused site allocations before the segment is first created:

```toml
[networks.underlay_dual_stack]
type = "underlay"
prefix = "192.0.2.0/24"
gateway = "192.0.2.1"
prefix_v6 = "2001:db8:20::/64"
dhcpv6_link_address = "2001:db8:20::1"
mtu = 1500
reserve_first = 5
```

`prefix_v6` is an optional IPv6 prefix in Classless Inter-Domain Routing (CIDR) notation that adds a second prefix to the same segment as the IPv4 `prefix`. Omitting it leaves this definition IPv4-only. `dhcpv6_link_address` is an optional IPv6 address used for exact matching of the relay's link-address. It can be outside the IPv6 prefix and requires an IPv6 prefix to be configured. The server prefers an exact link-address match and otherwise falls back to prefix containment. `gateway` applies only to IPv4, and `reserve_first` reserves the same number of leading addresses in each prefix. [IP and Network Configuration](ip-and-network-configuration.md) describes the physical interface and segment-type rules.

Apply the site configuration through the normal Core deployment workflow. Read the segment by UUID with [network-segment show](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/network-segment/network-segment-show.md#examples) and verify the stored `PREFIXES` before enabling DHCPv6.

### SLAAC Inference

`infer_slaac_eui64_addresses` is an optional per-network Boolean that defaults to `false` and applies to the whole segment. Set it at creation only for clients that derive Stateless Address Autoconfiguration (SLAAC) addresses from their MAC addresses using modified EUI-64. Verify `INFER SLAAC EUI-64` in the single-segment detail view; the list view does not display it.

For site-relayed INFORMATION-REQUEST messages and SOLICIT messages without IA_NA, Core can infer and persist the client's SLAAC address and refresh its DNS naming. Creating an inferred address requires all of the following:

- The segment uses `allocation_strategy = "dynamic"`, which is the default. Inference is disabled for `allocation_strategy = "reserved"`.
- The segment has exactly one IPv6 prefix, and that prefix is a `/64`.
- The interface has no existing IPv6 assignment.

## Enable the DHCPv6 Workload

After preparing the managed network and relay path, add the following to the site's Helm values. Replace the example addresses and server identifier with site allocations. If you supply Domain Name System (DNS) servers, use reachable IPv6 recursive resolvers:

```yaml
nico-dhcp:
  dhcp:
    v6Enabled: true
    # Replace with this site's stable identifier.
    v6ServerIdentifier: "020000000001"
    # Replace with a reachable IPv6 recursive resolver.
    v6DnsServers: "2001:db8:10::53"
  v6ExternalService:
    enabled: true
    annotations:
      # Replace with the IPv6 relay VIP.
      metallb.universe.tf/loadBalancerIPs: "2001:db8:10::67"
```

Apply through the site's normal Helm upgrade workflow, using the Core image and chart from the same repository revision as required by the [image compatibility policy](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/README.md#image-configuration). When upgrading from a revision without the `dhcp` and `v6ExternalService` maps, update both the chart and Core image. DSX, hardware-health, and PXE use their dual-stack listener defaults unless an explicit listener configuration overrides them. Setting `dhcp.v6Enabled: false` removes the v6 resources while preserving the v4 pod template. The v6 Deployment uses `Recreate` so old and replacement v6 pods do not serve simultaneously.

The example enables address allocation, not HTTP boot. Refer to [Helm Values](#helm-values) for the complete settings and defaults, then complete [Deployment Verification and Metrics](#deployment-verification-and-metrics).

## Add IPv6 to an Existing BMC Underlay

Use this procedure on an authorized **non-production** site to add IPv6 to the out-of-band network of an ingested host or DPU baseboard management controller (BMC). Keep IPv4 management active. Adding a prefix neither assigns a BMC address nor switches Redfish to IPv6. Only an unattached underlay is eligible; this is not a tenant or admin network operation.

### Check the Target and Address Plan

Before adding the prefix, complete these checks:

- If the BMC has a managed DNS name, confirm that queries for its domain reach `nico-dns` through the site resolver. Check reverse forwarding for the new IPv6 range separately: a rule for the existing IPv4 range does not cover it. See [Reverse DNS](../configuration/dns.md#reverse-dns).
- Verify the admin CLI's effective API URL and administrator mTLS identity against the intended test site. Check the serving Core `git_sha` in the [version report](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/version/version.md#examples) over a verified server connection. It must contain both [the prefix API](https://github.com/dsx-ai-factory/infra-controller/pull/8806) and [the managed BMC discovery fix](https://github.com/dsx-ai-factory/infra-controller/pull/8747). Upgrade if either change is absent. Confirm Site Explorer is enabled in Core. Check the client separately with `nico-admin-cli network-segment add-prefix --help`.
- Read the segment by UUID using [network-segment show](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/network-segment/network-segment-show.md#examples). The detail view must show `STATE: ready`, `TYPE: Underlay`, `DELETED: Not Deleted`, the all-zero `VPC` UUID, and exactly one IPv4 prefix. Record its prefix ID and settings. Check `config.mtu` in the segment's JSON and verify the link and routed IPv6 path support at least 1280 bytes.
- Select a pilot BMC. Use [machine-interfaces show](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces-show.md#examples) to find its interface UUID by MAC, then read that UUID in JSON. Confirm `interface_type` is `1` (BMC), `association_type` is `1` (machine), and the machine and segment IDs match your inventory. Record the current IPv4 address. Verify that every BMC the pilot can reach is already ingested, or keep IPv6 disabled on the other BMCs. A new endpoint without a managed machine owner can enter automatic preingestion, including reset.
- Choose an unused IPv6 network CIDR with an explicit length and no host bits. Do not supply an IPv6 gateway. Exclude addresses used by routers, relays, static devices, or other allocators, and leave usable capacity for clients. The optional `--reserve-first` holds back leading addresses (0 through 2,147,483,647; default 0). Core does not check the site's external allocations. Refer to the [DHCP Cutover Checklist](ip-and-network-configuration.md#dhcp-cutover-checklist).
- Check the relay's IPv6 Relay-Forward `link-address`; do not infer it from the packet source or Service VIP. To select this segment by exact match, supply that value as `--dhcpv6-link-address`. It must be unique, can lie outside the prefix, and must not redirect another link's traffic. If omitted, the received link-address must fall within the intended prefix and not match another segment's exact selector.
- Confirm and record the segment's allocation policy with the site operator; the segment readout does not include it. Appending a prefix preserves that policy. On a reserved segment, an IPv4 reservation does not provide a first IPv6 lease. Check the [reservation requirements](expected-machine-interfaces.md#allow-only-reserved-addresses) before selecting a pilot.

### Add and Activate the Prefix

1. Prepare IPv6 routing and the relay, but keep DHCPv6 forwarding and IPv6 router advertisements inactive on the target link until readback. Leave IPv4 and unrelated DHCPv6 links running. If traffic can already reach a running DHCPv6 service, Core can serve the new prefix immediately after commit. Isolate the pilot if the link is shared: router advertisements reach other clients on that link.
1. Run [network-segment add-prefix](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/network-segment/network-segment-add-prefix.md#options). It calls the Core administrator RPC `forge.Forge/AddNetworkSegmentPrefix`; there is no REST endpoint for this mutation. The required top-level `--cloud-unsafe-op=USERNAME` acknowledgement precedes the subcommand. It does not authenticate the operator or select a site. Replace the example username, UUID, and addresses with your verified values:

   ```bash
   nico-admin-cli --cloud-unsafe-op=admin network-segment add-prefix \
     --id 12345678-1234-5678-90ab-cdef01234567 --prefix 2001:db8::/64 \
     --reserve-first 5 --dhcpv6-link-address 2001:db8:ffff::1
   ```

1. Read the segment again by UUID. Under `PREFIXES`, confirm the original IPv4 prefix ID and settings, the new IPv6 CIDR, `Reserve First`, and `DHCPv6 Link`. If readback differs from your address plan, keep the target link inactive. There is no per-prefix update or removal operation. Escalate through the site's change process rather than deleting the occupied segment.
1. If the pilot needs a DHCPv6 lease on a reserved segment, [reserve the first IPv6 address for an IPv4-fixed host BMC](#reserve-the-first-ipv6-address-for-an-ipv4-fixed-host-bmc) or follow the [general reservation requirements](expected-machine-interfaces.md#allow-only-reserved-addresses) for other interfaces. Once any required reservation is verified, [enable the DHCPv6 workload](#enable-the-dhcpv6-workload) if needed. Activate the relay for the pilot, then enable the intended router advertisements and BMC client behavior. For stateful DHCPv6, advertise `M=1` and have the BMC request a lease. For SLAAC, advertise the segment's stored `/64` with `A=1`, `M=0`, and `O=1`. Verify the [inference prerequisites](#slaac-inference) before relying on an options-only request. Core does not learn arbitrary SLAAC addresses. If inference is disabled, use stateful DHCPv6 or plan a reviewed migration; there is no CLI or RPC to change the existing flag.

If the command times out, loses its reply, or cannot print its output, reread before retrying: Core might already have committed. An identical request returns the stored segment without another write while the target remains eligible. A different same-family prefix or setting fails. For `NOT_FOUND`, check the UUID. For `FAILED_PRECONDITION`, recheck the lifecycle, attachment, and stored settings. For `INVALID_ARGUMENT`, check the fields, prefix overlap, and relay selector. Correct local argument errors before sending a request. Check credentials for a permission error and serving versions for an unsupported RPC. For storage errors, inspect the Core logs, correct the cause, and reread. The prefix and any new reverse zone commit together.

### Reserve the First IPv6 Address for an IPv4-Fixed Host BMC

Use this procedure for an ingested host BMC on the pilot's reserved underlay, after prefix readback and just before activation. Keep DHCPv6 forwarding and router advertisements inactive. Confirm the Expected Machine's `bmc_ip_address` is the original IPv4 literal and its effective allocation policy is Fixed. **Do not edit the Expected Machine.** Its top-level fields and nested `host_bmc` describe [one reservation](expected-machine-interfaces.md#configure-host-bmc-allocation); editing the nested address can replace IPv4 instead of adding IPv6. Assign the second family to the existing machine interface.

1. Coordinate exclusive changes to this interface and both addresses with other operators and automation, including re-ingestion, through readback. Use the [verified site and administrator identity](#check-the-target-and-address-plan). List all interfaces and stop if you cannot obtain the complete list. Compare the six MAC bytes, ignoring letter case and separators. The inventory MAC must identify exactly one interface UUID across all segments. Read that UUID and its addresses:

   ```bash
   nico-admin-cli -a <api-url> machine-interfaces show
   nico-admin-cli -a <api-url> --format json machine-interfaces show <interface-id>
   nico-admin-cli -a <api-url> machine-interfaces show-addresses <interface-id>
   ```

1. Match JSON `id`, `mac_address`, `machine_id`, and `segment_id` to the pilot. Require `interface_type: 1` and `association_type: 1` (machine-owned BMC). Record `hostname` and `domain_id` for the DNS comparison after assignment. In `show-addresses`, require the original IPv4 `Address` with `Family` `IPv4` and `Type` `static`. Stop and reconcile any mismatch, including `dhcp` for that IPv4. If resuming and the exact IPv6 address recorded for this pilot is already `static`, skip the write and go to step 4 to verify the original assignment result and current addresses. Otherwise, stop if **any** IPv6 allocation exists.
1. Record one unused host IPv6 literal from the appended prefix on this segment. For the example `/64`, exclude its first and last addresses, the `Reserve First` range, and addresses held by routers, relays, static devices, or other allocators. Check site inventory, active interfaces, and [parked reservations](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces-show-reserved-addresses.md); a MAC can own an address without an active interface. Check the candidate with `nico-admin-cli -a <api-url> machine-interfaces show-reserved-addresses --address <unused-ipv6-address>`. Stop if it returns a reservation or the check fails. An empty result does not rule out external use. Immediately before assignment, repeat the interface and address reads. Proceed only with the same identity, original static IPv4, and no IPv6. The command can replace an allocation made since the read; it cannot require that IPv6 is still absent. Supply an address, not a CIDR:

   ```bash
   nico-admin-cli -a <api-url> machine-interfaces assign-address \
     <interface-id> <unused-ipv6-address>
   ```

1. Read the JSON and addresses again, even after an error or lost reply. Require unchanged identity, ownership, segment, and original static IPv4, plus the recorded IPv6 with `Family` `IPv6` and `Type` `static`. Record the current `hostname` and `domain_id`: assignment reconciles naming, so either value can differ from the baseline. Check any change against site naming policy before using the current name for DNS checks. Use both the command result and the readback to decide whether to proceed:

   - `Assigned static address <address> to interface <id>`: proceed only if readback matches.
   - `Replaced existing static address with <address> on interface <id>` (even for the same address) or `Replaced DHCP allocation with static address <address> on interface <id>` (also used for SLAAC): the replacement committed. Keep the link inactive and reconcile with the owner, even if readback matches. Do not remove an address or delete the interface to undo the write.
   - A lost or ambiguous reply: keep forwarding and router advertisements inactive. Matching addresses cannot tell you whether the command assigned or replaced an address. If IPv6 is absent, the request might still commit. Check the original result, for example the `assignment_status` in a Core `Static address assignment` log entry that you can tie to this request. Follow the corresponding outcome above. If the outcome is uncertain, do not retry or activate the link; escalate through the site's change process. Retry only after you confirm the request failed without committing, resolve the cause, and repeat the pre-write checks.
   - `FAILED_PRECONDITION`: another interface or parked MAC may own the address, or the target segment may conflict with IPv4. Leave the owner's address alone; select a verified alternative or correct the segment selection. The CLI rejects a missing or malformed interface UUID or IP literal before sending the request. After correcting a failure, repeat the pre-write checks.

The assignment records an address, not a lease. Before activation, managed DNS can already publish the AAAA record and Site Explorer can probe the stored address. Check IPv4 management using the original IPv4 literal because the hostname can resolve to IPv6. Save any assignment command output with the interface UUID and selected IPv6 address for a later resume. Return to [Add and Activate the Prefix](#add-and-activate-the-prefix) and resume with enabling the DHCPv6 workload if needed.

After activation, confirm the lease using the BMC's lease status or a packet capture. If you check the lease status, verify that the BMC reports an active DHCPv6 lease for the recorded IPv6 address. If you use a packet capture, match the `REPLY` to the pilot BMC's stateful DHCPv6 exchange through the intended relay. Check that its `IA_NA` contains an `IAADDR` for the recorded address with a nonzero valid lifetime. Confirm that the BMC uses that address, then [verify the pilot BMC](#verify-the-pilot-bmc).

After deletion or re-ingestion, recheck ownership and both families. The Expected Machine declaration alone cannot recreate this second reservation.

### Verify the Pilot BMC

Verify the following before expanding the rollout:

- Read the original interface UUID again. Compare the MAC, machine and segment IDs, and IPv4 address with the baseline. Use [machine-interfaces show-addresses](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces-show-addresses.md#examples) with that UUID. Compare the recorded IPv6 `Address` with the address the BMC actually uses. Expect `Type` to be `dhcp` for a dynamic pool lease, `static` for a Fixed, Retained, or operator-assigned Static address, or `slaac` for inference. A later stateful allocation can replace the inferred address.
- After activation, read the [Site Explorer endpoint report](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/site-explorer/site-explorer-get-report-endpoint.md#examples) for the original IPv4 and selected IPv6 literals. Record each `Report Version` or note that no row exists. Wait for an automatic probe of each address and read both reports again. Check `Exploration Pause` if an endpoint is not probed. There is no guaranteed probe deadline. Require a new or advanced report from the probe, `Endpoint Type` identifying a BMC, and an empty `Last Exploration Error`. A failed probe can advance the version and retain earlier inventory. Coordinate with other operators to leave endpoint errors intact during the check. If anyone clears an error, take a fresh baseline for that endpoint and wait for another automatic probe.
- At first discovery of a new address on a machine-owned BMC interface, `Preingestion State` starts at `Complete`, without starting another preingestion sequence. A refresh preserves an operator-requested retry. `Complete` is not evidence of a successful probe.
- Check the [machine health report](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine/machine-health-report-show.md) across successive Site Explorer audits. A never-classified endpoint can remain `Unknown` without a machine alert. Once classified as a BMC, persistent probe errors can raise `BmcExplorationFailure` and prevent allocations even if IPv4 still works. Stable machine health does not replace endpoint checks. Pause if either endpoint is absent, fails exploration, has unexpected ownership or preingestion, or if machine health changes between audits.
- For a BMC in a managed DNS domain, query the site resolver for the interface's current `<hostname>.<domain>`. The A answer must include the original IPv4 address and the AAAA answer must include the recorded IPv6 address. The IPv6 PTR must return that same interface name. Machine-ID aliases support forward lookups only. If a lookup misses after assignment, check forwarding and allow any [cached negative answer](../configuration/dns.md#server-behavior-worth-knowing) to expire before retrying. If the PTR is still missing, check the [address ownership and domain requirements](../configuration/dns.md#reverse-dns).
- Verify IPv4 Redfish access using the original IPv4 literal. Verify the IPv6 path separately; DNS or stored state does not establish switch, routing, or firmware support.

## Lease Handoff and Refusal

Firmware and the installed OS can use different DUIDs or IAIDs for the same NIC.
The hook redirects allocation to Core's IA_NA address. An assigned or released
lease can move to a new DUID or IAID only on the same MAC and Kea subnet.
For a dynamic Kea lease, once Kea marks the row `expired-reclaimed`, the hook
can offer the address to a different NIC selected by Core in the same subnet
before Kea flushes the row.
For MAC-based leases, both MACs must be identifiable. For DUID-only leases,
the hook uses the stored Core segment, DUID and IAID to identify the owner.
A replacement NIC or a DUID-only client on a different segment must start
a new allocation even if the DUID and IAID match. The hook refuses declined
leases and leases from another Kea subnet. RENEW and REBIND cannot transfer the reclaimed row.
Ordinary SOLICIT preserves the old row. REQUEST or jointly enabled Rapid
Commit persists the replacement in one native update. If a lease append fails
and Kea successfully rolls it back, the old target remains available for retry.
This handoff does not expire Core's assignment for the target address.
Reclamation of another expired allocation
candidate is a separate operation and can succeed before the target write fails.
Firmware RELEASE ends the local Kea lease without expiring Core's assignment.
Once Kea considers the released lease expired, the OS can reuse it without
waiting for a background reclamation pass. Hinted reuse validates the stored subnet
and MAC before changing the selected expired or released target. It defers retirement
until the replacement write succeeds. Successful rollback of a failed append
preserves the old row and its DNS metadata. If the OS never retries, the
retained row remains eligible for background reclamation and its scoped Core
expiry notification.
Background reclamation retains the normal scoped expiry notification, including
released firmware leases that the OS has not yet reclaimed. If Core's
`dhcp_lease_expiry_handling` is enabled, Core removes a dynamic DHCP allocation
only when its IPv6 address and MAC both match the notification. After removal,
the next discovery must allocate again. Static assignments survive expiry.
Expiry handling is disabled by default.

Kea 3 enables multithreading by default; the repository chart explicitly disables
it. For configurations that enable multithreading, the hook holds MAC and address guards
through native packet processing. Clients can retry after contention. Packet
receive and existing-lease validation report `lease_transaction_busy` when a
guard is busy. Existing-DUID paths
also validate their persisted lease snapshots and acquire each address guard
before native reservation cleanup or updates, including queued continuations.
A different relay MAC cannot use an unhinted firmware DUID/IAID request to
restore a stale owner after handoff. Unrelated clients can continue while Core
discovery is pending. Background reclamation retains acquired guards until the
pass finishes, so a competing client may need to retry. These guards coordinate
one Kea process, not external lease writers or multiple active servers.

A failed retirement write vetoes native reclamation before counters change and
before allocation or renewal continues. Kea 3's default memfile failure policy
stops the server on fatal storage I/O errors. The DHCPv6 chart mounts an
`emptyDir` at `/var/lib/kea`. Lease files survive a container restart in the
same Pod. To retain leases across Pod replacement, provide durable storage
and keep a single writer.
A custom `serve-retry-continue` policy permits in-process retries, but still
cannot bypass a refused retirement. Delayed RENEW or REBIND with the previous DUID or IAID is dropped with
`stale_lease_identity` and does not extend or replace the new owner's lease.
The identity check also applies to expired, released, and reclaimed rows.
A new boot stage must use SOLICIT/REQUEST or Rapid Commit to acquire ownership.
The receive-side drop sends no reply; a client that only retries RENEW/REBIND
recovers when it restarts discovery, according to its fallback policy and
remaining valid lifetime (the chart default is 7200 seconds). Refusal in the
native existing-lease path can return an IA-scoped failure. Inspect the `reason` label on
`carbide_dhcp_v6_requests_dropped_total` when diagnosing retries across boot stages.

After a failed append, the IPv6 memfile writer closes the file and attempts to
truncate it to the previous offset. Successful truncation removes any refused
bytes before Kea reopens the existing file without a create/truncate fallback.
A reopen failure follows the configured fatal-error policy. These guarantees
apply to failed appends in a single process and exclude power loss.

If truncation fails, the on-disk state is uncertain. Kea exits even with
`serve-retry-continue`. The stock Deployment automatically restarts the
container with the same lease file. Keep the Pod if you need to recover that
file. Deleting the Pod or scaling the Deployment to zero discards its
`emptyDir`. Recovery requires inspecting the retained file with the writer
stopped, repairing it if needed, and resuming service with the verified file.
For operator-controlled recovery across Pod replacement, use durable storage.

The chart leaves Kea's DHCP-DDNS service (D2) disabled. If a custom configuration enables
D2, successful replacement uses Kea 3's native chained request to remove the
old target's DUID/FQDN ownership before adding the new identity. This applies
when the hostname stays the same, changes, or is generated by Kea after allocation. If the new lease
does not request DNS updates or its hostname is scrubbed to empty, replacement
queues only the old owner's removal.
Failed persistence queues no replacement cleanup. D2 delivery and DNS-server
acceptance remain subject to Kea's configured queue, transport, and DNS policy.
The same ordering applies to hinted reuse of the selected expired or released target.
Reclamation of a different expired allocation candidate remains a separate operation
and may send that candidate's removal before the selected target is written.
With D2 enabled, the hook rejects differing shared-network, subnet, or pool
overrides of `ddns-send-updates`, `ddns-override-no-update`,
`ddns-override-client-update`, `ddns-replace-client-name`, `ddns-generated-prefix`,
`ddns-qualifying-suffix`, `hostname-char-set`, and `hostname-char-replacement`.
Configure these policies globally so post-allocation FQDN processing cannot
invalidate the handoff's cleanup decision. Identical scoped values are accepted;
TTL and conflict-resolution settings retain native Kea behavior.

## Deployment Verification and Metrics

For stateful DHCPv6, validate address allocation with a representative client through the actual relay and confirm that it receives an address from the managed IPv6 prefix. For SLAAC boot, confirm that an INFORMATION-REQUEST receives configuration without a lease and that Core records the client's inferred address. For machine-associated DUID-EN or DUID-UUID leases, verify that the relay supplies a usable option 79 with a representative client of that type.

Both independent DHCP metrics targets use the configured port (1089 by default). With ServiceMonitor enabled, the common `app.kubernetes.io/metrics` label discovers both through the named `http` port. Check both pod targets after the exchange:

```bash
curl --noproxy '*' -fsS 'http://192.0.2.10:1089/metrics'
curl --noproxy '*' -fsS 'http://[2001:db8:10::10]:1089/metrics'
```

Replace the example addresses with the actual v4 and v6 pod addresses. Confirm that the v6 request count increased and that the v4 endpoint remains independently reachable. [NICo Metrics](../observability/metrics.md) describes the metrics Service address-family policy and shared TCP listener behavior.

## Embedded iPXE Boot Over IPv6

Optional: complete this procedure to boot a host when DHCPv4 is unavailable. The host's UEFI firmware downloads and starts an iPXE EFI executable. That executable contains NICo's boot script, which configures networking and contacts the NICo PXE API for the next boot script.

### Check the Boot Prerequisites

Use a source revision containing the required DHCPv6 and embedded iPXE changes listed in [Implementation References](#implementation-references). Build the Core image, chart, and EFI artifacts from that revision.

For SLAAC boot, inspect `pxe/ipxe/local/embed.ipxe` at the served artifact's recorded source revision. The script must prefer `netX.dhcpv6/ip6` and fall back to `netX.ndp/ip6` when no lease exists. `netX` represents the selected interface. If you cannot verify the artifact's source revision, follow [Build and Deploy the EFI Artifacts](#build-and-deploy-the-efi-artifacts) with a revision containing the linked SLAAC implementation. A Core version or iPXE version banner alone does not prove that the served EFI artifact supports SLAAC boot.

Prepare the boot network and firmware with the following:

- A stateful DHCPv6 lease from NICo with router advertisements that set the managed-address flag (`M=1`), or the site-relayed SLAAC configuration described below. Additional SLAAC addresses are allowed with a stateful lease.
- A relay that supplies the client's Ethernet MAC address in RFC 6939 option 79. Embedded iPXE uses DUID-UUID, so it needs this relay metadata even if firmware previously used DUID-LL or DUID-LLT.
- UEFI firmware configured to HTTP boot over IPv6 and pass the boot URL to iPXE in its EFI device path. Loading an EFI file from local storage without that URL does not provide the PXE API endpoint.
- IPv6 routing to the boot server and every HTTP or HTTPS payload endpoint used by the returned boot script, including redirect targets. Provide AAAA records for hostname endpoints and advertise reachable IPv6 recursive resolvers through `dhcp.v6DnsServers`. Refer to [Helm Values](#helm-values) and [Unbound IPv6 Transport](../configuration/dns.md#unbound-ipv6-transport).

For SLAAC boot through a site DHCPv6 relay, configure all of the following:

- Set `M=0` and the other-configuration flag (`O=1`) in router advertisements.
- Advertise exactly one autonomous `/64` (`A=1`) that matches the managed segment's IPv6 prefix.
- Enable modified EUI-64 inference as described in [SLAAC Inference](#slaac-inference). Core uses the options-only INFORMATION-REQUEST to record iPXE's address.

This SLAAC boot path does not cover privacy addresses, multiple autonomous prefixes, or DPU-local boot. [Interface Selection](#interface-selection) explains the multi-interface limitation.

Before relying on inference, inspect the interface's stored addresses from your admin CLI environment. Use [machine-interfaces show](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces-show.md#examples) to find the interface UUID by MAC address. Then use [machine-interfaces show-addresses](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces-show-addresses.md#examples) with that UUID. Its `Address`, `Family`, and `Type` columns identify each stored assignment.

A DHCPv6 lease recorded during firmware bootstrap, a static address, or a fixed reservation prevents Core from adding an inferred SLAAC address. Core can reuse an already registered matching SLAAC address. A later stateful DHCPv6 allocation replaces the inferred SLAAC address, so iPXE must prefer that lease when both local addresses exist. Qualify the firmware exchange separately. Receiving an options-only reply does not prove that Core registered the address iPXE uses.

HTTPS endpoints require a certificate chain trusted by the deployed iPXE artifact. The build tasks retain upstream iPXE trust defaults and do not add a site-specific CA. A successful firmware download does not establish that iPXE trusts the same endpoint.

### Build and Deploy the EFI Artifacts

Follow [Generating Bootable Artifacts](../bootable_artifacts.md#3-build-ipxe-image) to build iPXE for each required architecture, `x86_64` or `aarch64`. The build tasks embed NICo's boot script and apply the HTTP IPv6 source-address patch.

Follow [Publish the EFI Files](../bootable_artifacts.md#publish-the-efi-files) to replace the served files while preserving the other boot artifacts. Updating DHCP configuration or Core does not replace an EFI file served separately.

### Configure the Boot Server

Set `nico-dhcp.dhcp.v6ProvisioningServer` to the provisioning server's IPv6 address in umbrella chart values. Use the bare address, without brackets, a port, a CIDR suffix, or surrounding whitespace. An empty or whitespace-only value disables generated URLs. Other values that are not IPv6 literals fail hook initialization.

For eligible UEFI HTTP boot clients, the DHCPv6 hook supplies option 59 with a URL in this format. The architecture is `x86_64` or `aarch64`:

```text
http://[<IPv6-address>]:8080/public/blobs/internal/<architecture>/ipxe.efi
```

The server must expose this path over IPv6 HTTP on TCP port 8080 to boot clients, including `ipxe.efi` for each required architecture. It must also expose `/api/v0/pxe/` on the same scheme and port. A static-file server alone is insufficient. Preserve the client's source address on PXE API requests: NICo identifies the booting interface from the connection's source IP, not `X-Forwarded-For`.

For the bundled `nico-pxe` external Services, configure the following settings under `nico-pxe.externalService` in umbrella chart values. The address-family settings apply to both external ports, 8080 and 80:

- Set `enabled` to `true`. The default is `false`.
- Use `ipFamilyPolicy: RequireDualStack` when DHCPv4 or other IPv4 PXE clients still need these Services. Set `ipFamilies: [IPv4, IPv6]` for an IPv4-primary Service or `[IPv6, IPv4]` for an IPv6-primary Service.
- Use `ipFamilyPolicy: SingleStack` with `ipFamilies: [IPv6]` only when no IPv4 exposure is needed through these Services. This configuration does not preserve IPv4 PXE access. Both family settings default to empty, which preserves Kubernetes defaults.
- Keep `port` at its default of `8080` and `alternatePort` at its default of `80`. Setting `alternatePort` to `0` disables the companion Service on port 80.
- Keep `externalTrafficPolicy` at its default of `Local` to preserve client source addresses. Route external traffic through nodes with serving PXE pods.

An existing Service's primary address family, the first entry in `ipFamilies`, cannot change in place. Preserve that family when adding a second one.

Provision an IPv6 address reachable from boot clients through the site's load balancer. Set `nico-dhcp.dhcp.v6ProvisioningServer` to that address. The chart does not automatically copy the Service address into this setting.

For an explicit MetalLB address reservation, set `metallb.universe.tf/loadBalancerIPs` in `nico-pxe.externalService.annotations`. Use an IPv6 VIP from the site's IPv6 pool. For dual-stack exposure, include the retained IPv4 VIP and the IPv6 VIP as a comma-separated string. Omitting the annotation permits automatic address allocation. Configure the matching address pools and advertisement or routing.

The cluster and CNI must provide IPv6 pod addresses and backend endpoints for PXE, and the PXE listener must accept IPv6 connections. An IPv6 Service or VIP alone does not provide IPv6 connectivity to its pods.

Apply the values through the site's Helm upgrade workflow. Provisioning-address changes take effect after the DHCPv6 pod restarts. The configuration checksum triggers that rollout. [HTTP Boot Options](#http-boot-options) describes client eligibility and explicit API URL overrides.

### Follow the Boot Sequence

Firmware and iPXE configure networking separately. The handoff proceeds as follows:

1. UEFI firmware downloads and starts `ipxe.efi` using the HTTP boot URL from DHCPv6 option 59 or a firmware-configured boot option. Firmware exposes that URL in its EFI device path, which iPXE uses as its current working URI (`cwuri`).
1. NICo's embedded script tries DHCPv4 first. If DHCPv4 succeeds, it contacts the PXE API at `http://${next-server}` on port 80. A later HTTP failure does not switch to IPv6.
1. If DHCPv4 fails, the script configures IPv6 and selects the lease in `netX.dhcpv6/ip6` when present. Otherwise, it selects the SLAAC address from Neighbor Discovery Protocol (NDP) settings in `netX.ndp/ip6`. It binds HTTP and HTTPS requests to the selected address and interface through `http-source6`. Core must have registered that exact source address.
1. On the IPv6 path, iPXE requests `/api/v0/pxe/boot` using the firmware-provided URL's scheme, server, and port. The root-relative API path replaces the EFI-file path. It is not appended to the artifact's directory.
1. iPXE executes the returned boot script. That script supplies its own payload URLs. Reusing the firmware's server for the PXE API does not rewrite them.

For example, a firmware URL of `http://[2001:db8:10::10]:8080/public/blobs/internal/x86_64/ipxe.efi` gives iPXE the API endpoint `http://[2001:db8:10::10]:8080/api/v0/pxe/boot`. The machine-information request uses `/api/v0/pxe/whoami` on the same server and port. iPXE does not discover another server when that endpoint is unusable.

Without site configuration or API overrides, the standard PXE template uses `http://carbide-pxe.forge` as its static payload base. That hostname needs an AAAA record and IPv6 reachability on port 80, even when firmware loads iPXE from an IPv6 literal on port 8080.

### Verify the Boot Handoff

Use a representative host through the actual relay path. Confirm each stage before proceeding to the next:

1. Firmware retrieves the intended architecture's EFI artifact and starts NICo's embedded script, which prints the NICo version banner.
1. For stateful boot, confirm that iPXE obtains its own DHCPv6 lease. For SLAAC boot, confirm its options-only INFORMATION-REQUEST completes through the site relay. An options-only reply is not a lease. A successful firmware exchange alone does not prove either iPXE path.
1. On the host, select **iPXE Debug Shell** from the NICo menu and run `show http-source6`. The value has the form `<IPv6-address>%<interface>`. Compare the address before `%` with Core's stored `Address`, using the commands in [Check the Boot Prerequisites](#check-the-boot-prerequisites). For SLAAC inference, expect `Family` to be `IPv6` and `Type` to be `slaac`. A missing setting means no IPv6 HTTP source binding is set, not that the artifact lacks SLAAC support. Run `exit` to return to the menu.
1. The PXE API identifies the interface. The menu's **Print information about this machine** entry displays its stored hostname under the FQDN (fully qualified domain name) label, along with its MAC address. It does not display IP addresses, gateways, or DNS settings.
1. The returned boot script retrieves its payloads and completes the intended operating-system boot.

Firmware configuration and platform qualification are separate from the iPXE handoff, as tracked in [Configure Hosts to HTTP Boot Over IPv6](https://github.com/dsx-ai-factory/infra-controller/issues/7173). Reaching iPXE or the PXE API does not establish a complete Core-managed operating-system boot.

### Diagnose the Embedded Handoff

If IPv6 configuration fails, iPXE exits before checking for an address or boot URL. Check router advertisements and the DHCPv6 exchange through the relay. After configuration succeeds, a missing prerequisite produces one of these diagnostics:

| Message | Check |
| --- | --- |
| "NICo IPv6 boot requires a DHCPv6 lease or SLAAC address." | Neither `netX.dhcpv6/ip6` nor `netX.ndp/ip6` is present on the selected interface. Check the lease or SLAAC configuration. |
| "NICo IPv6 boot requires an inherited HTTP boot URI." | Confirm that firmware passes the HTTP or HTTPS URL used to load `ipxe.efi` in its EFI device path. |

The address diagnostic checks local iPXE settings, not Core registration. An NDP setting alone does not prove usable SLAAC. Non-autonomous or non-`/64` prefixes do not satisfy the router-advertisement requirements in [Check the Boot Prerequisites](#check-the-boot-prerequisites).

An unregistered SLAAC address passes the local check but fails later when the PXE API looks up the source address. That failure returns to the NICo menu and its normal retry flow. It does not automatically return to firmware or select another interface. Repeat the stored-segment and stored-address checks in [Check the Boot Prerequisites](#check-the-boot-prerequisites), and confirm that relay option 79 supplies the client's MAC. Core also rejects inference if another interface already owns the derived address.

Kea caches successful options-only responses for 60 seconds from insertion. Repeated requests can receive the cached reply without a new Core registration attempt; they do not extend that expiry. After correcting address state, repeat [Verify the Boot Handoff](#verify-the-boot-handoff) after the cached response expires. Confirm the stored address after a fresh eligible request reaches Core. Cache expiry alone does not send a request or repair the record.

The diagnostic "NICo IPv6 boot requires a stateful DHCPv6 lease." identifies an artifact without the SLAAC fallback. Follow [Build and Deploy the EFI Artifacts](#build-and-deploy-the-efi-artifacts) using a revision containing the linked SLAAC implementation. The absence of that diagnostic alone does not establish support.

For a fetch failure, check IPv6 reachability, DNS, the boot URL's port, and the root-relative API paths. While HTTP source binding is active, an IPv4-only destination does not trigger IPv4 fallback. This also applies to redirects and payload URLs.

If the returned script reports "Failed to fetch custom_ipxe", inspect the accompanying Core error. For an unknown host interface, confirm that NICo records the client's address and the PXE API receives that same source address. A proxy or NAT that substitutes another source address prevents this lookup. The machine-information errors "Could not load interface" and "Could not load instructions" indicate missing discovery data in the API response.

## Reference

### Helm Values

Set these under `nico-dhcp:` in umbrella chart values, or at the top level for a direct `nico-dhcp` subchart installation.

<ParamField path="config.kea.declineProbationPeriod" type="integer">
Default: `900`. Kea decline quarantine in seconds, shared by both structured configurations. Explicit zero is retained.
</ParamField>

<ParamField path="dhcp.interface" type="string">
Default: `eth0`. Pod interface name used by DHCPv6. The template also supplies this default when the stored value is absent.
</ParamField>

<ParamField path="dhcp.v6DnsServers" type="string">
Default: empty. Comma-separated IPv6 literals for DNS resolvers, emitted in DHCPv6 option 23 in input order. Whitespace is trimmed, empty entries are skipped, and duplicates are retained. An empty value omits the option.
</ParamField>

<ParamField path="dhcp.v6DuidLeases" type="boolean">
  Enables DUID-only stateful requests when the relay omits option 79. Defaults to `false`. Set the permitted segment names in Core as described under [DUID-only leases](#duid-only-leases).
</ParamField>

<ParamField path="dhcp.v6Enabled" type="boolean">
Default: `false`. Creates the IPv6 Deployment, ConfigMap, and data and metrics Services only when true. Absent maps in stored pre-IPv6 values leave IPv6 disabled.
</ParamField>

<ParamField path="dhcp.v6NtpServers" type="string">
Default: empty. Comma-separated IPv6 literals, emitted as one Network Time Protocol (NTP) option 56 per server. Kea groups unicast servers before multicast servers, preserving input order within each group. Whitespace is trimmed, empty entries are skipped, and duplicates are retained. An empty value omits the option.
</ParamField>

<ParamField path="dhcp.v6ProvisioningServer" type="string">
Default: empty. Optional IPv6 literal for HTTP boot URLs generated by the DHCPv6 hook. Omission or an empty value disables URL generation. [Configure the Boot Server](#configure-the-boot-server) describes deployment requirements, and [HTTP Boot Options](#http-boot-options) describes client conditions and reply options.
</ParamField>

<ParamField path="dhcp.v6RapidCommit" type="boolean">
Default: `false`. A SOLICIT gets a single REPLY only when the client also requests Rapid Commit. Otherwise, use SOLICIT, ADVERTISE, REQUEST, and REPLY.
</ParamField>

<ParamField path="dhcp.v6ServerIdentifier" type="string" required>
A quoted string of exactly 12 hexadecimal digits, with no separators. Required when DHCPv6 is enabled.
</ParamField>

<ParamField path="metrics.port" type="integer | string">
Default: `1089`. Integer or quoted decimal string without leading zeros, from 1 through 65535. Controls both metrics Services and the DHCPv6 hook listener. Keep the DHCPv4 hook endpoint aligned for Service scraping.
</ParamField>

<ParamField path="v6ExternalService.annotations" type="map">
Default: empty map. Service annotations. Set `metallb.universe.tf/loadBalancerIPs` to the IPv6 VIP when using MetalLB. Disabled Services can retain blank site placeholders.
</ParamField>

<ParamField path="v6ExternalService.enabled" type="boolean">
Default: `false`. Adds the IPv6 LoadBalancer Service when DHCPv6 is also enabled. An absent map is disabled.
</ParamField>

The chart renders `hook-dns-servers-ipv6`, `hook-ntp-servers-ipv6`, `hook-provisioning-server-ipv6`, and `hook-rapid-commit-v6`. It also renders `hook-duid-leases-v6` when `dhcp.v6DuidLeases` is true. Invalid IPv6 literals fail hook initialization. Helm rejects an invalid server identifier, non-Boolean Rapid Commit, and invalid metrics port types or bounds before startup.

DHCPv6 reuses `config.kea.hookParameters.nicoApiUrl`. An empty value derives the API URL from `apiServiceName` and `namespaceOverride`, falling back to the release namespace when `namespaceOverride` is empty. Its metrics listener binds `[::]:<metrics.port>`. DHCPv4 structured configuration preserves the complete address and port from `config.kea.hookParameters.nicoMetricsEndpoint`. Set its port to match `metrics.port` for Service scraping. The v4 `config.enabled` and `config.keaConfigJsonRaw` controls apply only to the v4 ConfigMap. A raw or externally managed v4 configuration must itself match the metrics Service port.

### HTTP Boot Options

[Check the Boot Prerequisites](#check-the-boot-prerequisites) and [Configure the Boot Server](#configure-the-boot-server) describe the required artifacts, firmware, and server configuration.

The DHCPv6 hook adds boot options only for SOLICIT, REQUEST, RENEW, REBIND, and INFORMATION-REQUEST, not CONFIRM, RELEASE, or DECLINE. Stateful replies that refuse address allocation receive no hook-added boot options. Options-only requests remain eligible.

When the hook adds option 59, 16, or 61, it replaces the corresponding native Kea `option-data` value. If the hook does not add one of these options, it leaves any native value for that option unchanged.

For either URL source, the client's option request option (ORO) must include boot-file URL option 59. Otherwise, the hook adds no boot options. The hook accepts an explicit URL in the API's optional `DhcpRecord.booturl` field. Site DHCP discovery leaves this field unset. It is not a Helm setting. URL selection follows these rules:

1. A nonempty API `booturl` is returned unchanged, even without a provisioning address, HTTP vendor class, or supported architecture.
1. An explicitly empty API `booturl` disables hook-added boot options without selecting a generated default.
1. When API `booturl` is absent, generation requires a configured provisioning address and an HTTP boot client with a supported architecture.

For generation, the client's vendor-class option 16 must include a data entry exactly equal to `HTTPClient` or beginning with `HTTPClient:`. Matching is case-sensitive. The hook selects the first supported HTTP boot architecture from client system architecture type option 61, using the client's preference order:

- Architecture code 16 selects the `x86_64` directory.
- Architecture code 19 selects the `aarch64` directory.

Other architecture codes are skipped. Without a supported architecture in option 61, the hook does not generate a URL. Architecture text in the vendor-class string does not replace option 61.

For a generated URL, the hook also adds option 61 with only the selected architecture, whether or not the ORO requests option 61. It adds no architecture option for an explicit API `booturl`.

The hook adds the `HTTPClient` marker in option 16 only when it returns option 59 and all of these conditions hold:

- The ORO requests option 16.
- The client supplies an HTTP vendor class as described above.
- The selected URL uses HTTP or HTTPS.
- The URL host is an IPv6 literal, or IPv6 DNS servers are configured through `dhcp.v6DnsServers` or `hook-dns-servers-ipv6`.

The reply preserves the enterprise number from the matching request vendor class and returns the bare `HTTPClient` value. With a hostname or IPv4-literal URL and no IPv6 DNS, the hook still adds option 59 but omits the `HTTPClient` marker. This preserves compatibility with EFI Development Kit II (EDK2) firmware, which can reject a marked offer before trying a firmware-configured URL without IPv6 DNS.

### Interface Selection

The supplied `ipxe.efi` uses the firmware's boot network device (`snponly`). Native-driver variants such as `golan.efi` can expose multiple supported interfaces. The following selection rule applies to interfaces visible to the chosen build.

iPXE's IPv6 configuration command stops at the first successfully configured interface. NICo's embedded script selects its DHCPv6 lease or NDP SLAAC address only after that selection. It does not try another interface if the selected interface has neither address, or if Core has not registered its source address.

Provide a NICo lease or a registered modified EUI-64 SLAAC address on the interface iPXE selects. Continuing to another suitable interface requires an embedded-script change, not a DHCP server setting.

### Custom Scripts and Network Reconfiguration

The `http-source6` setting binds HTTP and HTTPS requests to an IPv6 address and interface. On the IPv6 boot path, NICo sets it to the DHCPv6 lease or, if no lease is present, the NDP SLAAC address. Network commands in a custom script do not clear this setting automatically.

To rerun NICo's network configuration, press p at the boot or retry prompt and choose **Boot according to NICo workflow**. This action clears `http-source6`, tries DHCPv4, and establishes a new binding if it selects IPv6. **Print information about this machine** also reruns network configuration. **Retry boot** returns to the startup prompt, which runs the workflow after a four-second timeout. An idle menu selects the workflow after five seconds. Entering the menu or **iPXE Debug Shell** does not itself clear the binding.

A custom script can run `clear http-source6` before payload downloads that need normal address-family and source-address selection. Clearing the setting does not configure IPv4 or add routes. Keep or restore an address that NICo recognizes before making further PXE API requests.

On either address-family path, iPXE retries a failed one-time custom PXE script if the response marks it retryable. It waits 30 seconds and executes the cached script again without another `/api/v0/pxe/boot` request. A cached retry does not rerun network configuration, so it retains any `http-source6` change made by your script. Retries continue until execution succeeds or you press p during the retry prompt to return to the menu. Payload downloads can repeat.

Starting the NICo workflow again, including through a menu timeout, discards that cached script and sends a new boot request. Core consumes a one-time request when it supplies the script, not when the script finishes successfully. Submit another one-time request if you need the new workflow to fetch it again.

### Implementation References

The following references identify the source changes and their tracked scope:

- [DHCP/06: Deploy Kea DHCPv6, Metrics, and Helm](https://github.com/dsx-ai-factory/infra-controller/issues/2388) tracks the opt-in service deployment.
- [feat(dhcp): return HTTP boot URLs from the site DHCPv6 server](https://github.com/dsx-ai-factory/infra-controller/pull/7574) implements [Return HTTP Boot URLs From the Site DHCPv6 Server](https://github.com/dsx-ai-factory/infra-controller/issues/7171).
- [feat(ipxe): boot from IPv6-only provisioning networks](https://github.com/dsx-ai-factory/infra-controller/pull/7650) implements [Boot Through the Embedded iPXE Script on IPv6-Only Networks](https://github.com/dsx-ai-factory/infra-controller/issues/7172).
- [feat(ipxe): support SLAAC boot through site DHCPv6 relays](https://github.com/dsx-ai-factory/infra-controller/pull/8290) implements [Support iPXE SLAAC Boot Through Site DHCPv6 Relays](https://github.com/dsx-ai-factory/infra-controller/issues/8279).
