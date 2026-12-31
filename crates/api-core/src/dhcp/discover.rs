/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
use std::net::{IpAddr, Ipv4Addr};

use ::rpc::forge as rpc;
use carbide_network::ip::{IdentifyAddressFamily, IpAddressFamily};
use carbide_uuid::machine::{HostMachineId, MachineId};
use carbide_uuid::network::NetworkSegmentId;
use db::dhcp_entry::DhcpEntry;
use db::{self, expected_machine, machine_interface};
use mac_address::MacAddress;
use model::allocation_type::AllocationType;
use model::dhcp_option_set::DhcpOverrides;
use model::dpa_interface::DpaInterface;
use model::expected_machine::{ExpectedInterface, ExpectedInterfaceIpAllocation};
use model::machine::MachineInterfaceSnapshot;
use model::machine_interface::InterfaceType;
use model::network_segment::{
    AllocationStrategy, NetworkSegment, NetworkSegmentSearchConfig, NetworkSegmentType,
};
use model::os::OperatingSystemVariant;
use sqlx::PgConnection;
use tonic::{Request, Response};

use crate::CarbideError;
use crate::api::Api;
use crate::dhcp::v6;

// MTU for both the underlay and overlay networks on
// the E/W Fabric
const SPX_MTU: i32 = 9000;

/// Given a desired IP address, compute the relay address by toggling the LSB.
fn get_relay_from_desired(desired: Ipv4Addr) -> Ipv4Addr {
    let ip_u32 = u32::from(desired);
    let relay_u32 = ip_u32 ^ 1;
    Ipv4Addr::from(relay_u32)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DhcpMessageKind {
    V4Discover,
    V6Solicit,
    V6Request,
    V6InfoRequest,
}

/// Validate DHCP protocol fields and return the internal routing values.
fn parse_discovery_protocol(
    address_family: Option<i32>,
    message_kind: Option<i32>,
    inferred_family: IpAddressFamily,
    duid: Option<&[u8]>,
) -> Result<(IpAddressFamily, Option<DhcpMessageKind>), CarbideError> {
    let (address_family, message_kind) = match (address_family, message_kind) {
        // Legacy callers omit both fields and are IPv4-only.
        (None, None) => {
            if inferred_family == IpAddressFamily::Ipv6 {
                return Err(CarbideError::InvalidArgument(
                    "address_family and message_kind are required for DHCPv6".to_string(),
                ));
            }
            if duid.is_some() {
                return Err(CarbideError::InvalidArgument(
                    "duid is invalid for DHCPv4 requests".to_string(),
                ));
            }
            return Ok((inferred_family, None));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(CarbideError::InvalidArgument(
                "address_family and message_kind must be provided together".to_string(),
            ));
        }
        (Some(address_family), Some(message_kind)) => (address_family, message_kind),
    };

    let address_family = rpc::AddressFamily::try_from(address_family).map_err(|_| {
        CarbideError::InvalidArgument("unknown address_family or message_kind".to_string())
    })?;
    let message_kind = rpc::MessageKind::try_from(message_kind).map_err(|_| {
        CarbideError::InvalidArgument("unknown address_family or message_kind".to_string())
    })?;

    // Explicit unspecified values are invalid; callers should omit both fields for legacy v4.
    if address_family == rpc::AddressFamily::Unspecified
        || message_kind == rpc::MessageKind::Unspecified
    {
        return Err(CarbideError::InvalidArgument(
            "address_family and message_kind must be specified".to_string(),
        ));
    }

    let declared_family = match address_family {
        rpc::AddressFamily::V4 => IpAddressFamily::Ipv4,
        rpc::AddressFamily::V6 => IpAddressFamily::Ipv6,
        _ => {
            return Err(CarbideError::InvalidArgument(
                "unknown address_family or message_kind".to_string(),
            ));
        }
    };

    if declared_family != inferred_family {
        return Err(CarbideError::InvalidArgument(
            "address_family must match relay/link-address family".to_string(),
        ));
    }

    // Route only compatible family/kind pairs.
    match (address_family, message_kind) {
        (rpc::AddressFamily::V4, rpc::MessageKind::V4Discover) => {
            if duid.is_some() {
                return Err(CarbideError::InvalidArgument(
                    "duid is invalid for DHCPv4 requests".to_string(),
                ));
            }
            Ok((IpAddressFamily::Ipv4, Some(DhcpMessageKind::V4Discover)))
        }
        (rpc::AddressFamily::V4, _) => Err(CarbideError::InvalidArgument(
            "ADDRESS_FAMILY_V4 requires MESSAGE_KIND_V4_DISCOVER".to_string(),
        )),
        (rpc::AddressFamily::V6, rpc::MessageKind::V6Solicit) => {
            require_dhcpv6_duid(duid)?;
            Ok((IpAddressFamily::Ipv6, Some(DhcpMessageKind::V6Solicit)))
        }
        (rpc::AddressFamily::V6, rpc::MessageKind::V6Request) => {
            require_dhcpv6_duid(duid)?;
            Ok((IpAddressFamily::Ipv6, Some(DhcpMessageKind::V6Request)))
        }
        (rpc::AddressFamily::V6, rpc::MessageKind::V6InfoRequest) => {
            require_dhcpv6_duid(duid)?;
            Ok((IpAddressFamily::Ipv6, Some(DhcpMessageKind::V6InfoRequest)))
        }
        (rpc::AddressFamily::V6, _) => Err(CarbideError::InvalidArgument(
            "ADDRESS_FAMILY_V6 requires a DHCPv6 message_kind".to_string(),
        )),
        _ => Err(CarbideError::InvalidArgument(
            "unknown address_family or message_kind".to_string(),
        )),
    }
}

/// Ensure a DHCPv6 request carries a non-empty DUID.
fn require_dhcpv6_duid(duid: Option<&[u8]>) -> Result<(), CarbideError> {
    if duid.is_some_and(|duid| !duid.is_empty()) {
        Ok(())
    } else {
        Err(CarbideError::MissingArgument("duid"))
    }
}

/// Ensure the selected segment is enabled for DHCPv6.
fn ensure_dhcpv6_enabled(segment: &NetworkSegment) -> Result<(), CarbideError> {
    // A segment must carry at least one IPv6 prefix to serve DHCPv6 options.
    if segment
        .prefixes
        .iter()
        .any(|prefix| prefix.prefix.is_ipv6())
    {
        Ok(())
    } else {
        Err(CarbideError::FailedPrecondition(format!(
            "DHCPv6 request received for network segment {} without an IPv6 prefix",
            segment.id
        )))
    }
}

/// Extract string representations of IPv4 NTP servers only, preserving the
/// DHCPv4 option 42 contract. Kea renders `DhcpRecord.ntp_servers` as DHCPv4
/// option 42 (an IPv4 address list), so IPv6 entries are excluded.
fn filter_ipv4_ntp_strings(servers: &[IpAddr]) -> Vec<String> {
    servers
        .iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => Some(v4.to_string()),
            IpAddr::V6(_) => None,
        })
        .collect()
}

/// Build an options-only DHCPv6 response for a segment without observing an interface.
async fn options_only_dhcpv6_record_from_segment(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    segment: &NetworkSegment,
    ntp_servers: &[IpAddr],
) -> Result<rpc::DhcpRecord, CarbideError> {
    // Preserve the cache invalidation marker returned by normal DHCP records.
    let last_invalidation_time = db::dhcp_record::last_invalidation_time(&mut *txn).await?;

    Ok(rpc::DhcpRecord {
        machine_id: None,
        machine_interface_id: None,
        segment_id: Some(segment.id),
        subdomain_id: segment.config.subdomain_id,
        fqdn: String::new(),
        mac_address: mac_address.to_string(),
        address: String::new(),
        mtu: segment.config.mtu,
        prefix: String::new(),
        gateway: None,
        booturl: None,
        last_invalidation_time: Some(last_invalidation_time.into()),
        ntp_servers: filter_ipv4_ntp_strings(ntp_servers),
        dns_servers: vec![],
    })
}

/// Build an options-only DHCPv6 response from interface metadata.
async fn options_only_dhcpv6_record_from_interface(
    txn: &mut PgConnection,
    machine_interface: &MachineInterfaceSnapshot,
    segment: &NetworkSegment,
    ntp_servers: &[IpAddr],
) -> Result<rpc::DhcpRecord, CarbideError> {
    // Resolve FQDN metadata from the interface domain when one is attached.
    let fqdn_domain_id = machine_interface.domain_id.or(segment.config.subdomain_id);
    let fqdn = if let Some(domain_id) = fqdn_domain_id {
        let domain = db::dns::domain::find_by_uuid(&mut *txn, domain_id)
            .await?
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "domain",
                id: domain_id.to_string(),
            })?;
        format!("{}.{}", machine_interface.hostname, domain.name)
    } else {
        String::new()
    };

    // Preserve the cache invalidation marker returned by normal DHCP records.
    let last_invalidation_time = db::dhcp_record::last_invalidation_time(&mut *txn).await?;

    Ok(rpc::DhcpRecord {
        machine_id: machine_interface.machine_id,
        machine_interface_id: Some(machine_interface.id),
        segment_id: Some(segment.id),
        subdomain_id: segment.config.subdomain_id,
        fqdn,
        mac_address: machine_interface.mac_address.to_string(),
        address: String::new(),
        mtu: segment.config.mtu,
        prefix: String::new(),
        gateway: None,
        booturl: None,
        last_invalidation_time: Some(last_invalidation_time.into()),
        ntp_servers: filter_ipv4_ntp_strings(ntp_servers),
        dns_servers: vec![],
    })
}

/// Ensure a stateful DHCP allocation exists for the requested family.
///
/// DHCPv6 stateful allocations are authoritative over prior inferred SLAAC
/// addresses:
/// both are IPv6 rows on the same interface, so the existing unique family index
/// requires replacing the inferred row before allocating the DHCP lease.
async fn ensure_dhcp_address_for_family(
    txn: &mut PgConnection,
    machine_interface: &MachineInterfaceSnapshot,
    segment: &NetworkSegment,
    parsed_mac: MacAddress,
    address_family: IpAddressFamily,
    locked_segment_ids: &[NetworkSegmentId],
    expected_interface: Option<&ExpectedInterface>,
) -> Result<(), CarbideError> {
    let mut existing_allocation_type =
        db::machine_interface_address::find_allocation_type_for_family(
            &mut *txn,
            machine_interface.id,
            address_family,
        )
        .await?;

    // Fixed preallocation may already have assigned an authoritative address.
    if matches!(
        existing_allocation_type,
        Some(AllocationType::Dhcp | AllocationType::Static)
    ) {
        return Ok(());
    }

    if !locked_segment_ids.contains(&segment.id) {
        return Err(CarbideError::FailedPrecondition(format!(
            "network segment {} changed during DHCP interface reconciliation",
            segment.id,
        )));
    }

    // The segment is already locked. Both families need the interface lock
    // before inserting: otherwise the insert can wait on a static writer's
    // parent lock while that writer waits on our address-family index entry.
    let current_segment_id =
        db::machine_interface::lock_for_address_assignment(&mut *txn, machine_interface.id).await?;
    existing_allocation_type = db::machine_interface_address::find_allocation_type_for_family(
        &mut *txn,
        machine_interface.id,
        address_family,
    )
    .await?;
    if current_segment_id != segment.id
        && matches!(existing_allocation_type, None | Some(AllocationType::Slaac))
    {
        return Err(CarbideError::FailedPrecondition(format!(
            "network segment changed for interface {} during DHCP allocation",
            machine_interface.id,
        )));
    }

    match existing_allocation_type {
        None => {}
        Some(AllocationType::Slaac) if address_family == IpAddressFamily::Ipv6 => {
            db::machine_interface_address::delete_by_interface_family(
                &mut *txn,
                machine_interface.id,
                address_family,
                AllocationType::Slaac,
            )
            .await?;
        }
        Some(_) => return Ok(()),
    }

    tracing::info!(
        machine_interface_id = %machine_interface.id,
        client_mac_address = %parsed_mac,
        ?address_family,
        "Interface missing DHCP address for family, allocating from segment"
    );

    let initial_allocation = db::machine_interface::can_apply_expected_allocation(
        &mut *txn,
        machine_interface.id,
        address_family,
    )
    .await?;
    // Preserve the ordinary Reserved-segment rejection. Only Preserved can
    // restore an earlier lifetime's reservation instead of drawing from a pool.
    if segment.config.allocation_strategy == AllocationStrategy::Reserved
        && !(initial_allocation
            && expected_interface.is_some_and(|interface| {
                interface.ip_allocation == Some(ExpectedInterfaceIpAllocation::Preserved)
            }))
    {
        return Err(CarbideError::internal(format!(
            "segment {} configured for static DHCP leases only; no static reservation for MAC {parsed_mac}",
            segment.config.name,
        )));
    }
    // Addresses that already exist returned above. A managed device keeps getting
    // addresses; an interface without an owner needs an expected device declaration.
    // Read the owner columns from the locked row: a cleanup can release the
    // interface after the caller read its snapshot, and it keeps the association type.
    if segment.config.ignore_unexpected_devices {
        let locked_interface =
            db::machine_interface::find_one(&mut *txn, machine_interface.id).await?;
        let has_owner = locked_interface.machine_id.is_some()
            || locked_interface.attached_dpu_machine_id.is_some()
            || locked_interface.switch_id.is_some()
            || locked_interface.power_shelf_id.is_some();
        if !has_owner {
            db::machine_interface::validate_expected_device(&mut *txn, segment, parsed_mac).await?;
        }
    }

    if initial_allocation
        && let Some(expected_segment_type) =
            expected_interface.and_then(ExpectedInterface::segment_type_guard)
        && segment.config.segment_type != expected_segment_type
    {
        return Err(CarbideError::FailedPrecondition(format!(
            "expected interface {parsed_mac} must allocate on a {expected_segment_type} segment, not {}",
            segment.config.segment_type,
        )));
    }
    db::machine_interface::initialize_dhcp_address_for_family(
        txn,
        machine_interface,
        segment,
        address_family,
        expected_interface.filter(|_| initial_allocation),
    )
    .await?;

    Ok(())
}

// Overlay IP address request from DPA. DPA tells us
// what IP address it wants (calculated algorithmically
// from the underlay IP address). So we just allocate
// that desired address and update the DB.
async fn handle_overlay_from_dpa(
    txn: &mut PgConnection,
    dpa_if: &mut DpaInterface,
    macaddr: MacAddress,
    desired_addr: IpAddr,
    ntp_servers: &[IpAddr],
) -> Result<Option<Response<rpc::DhcpRecord>>, CarbideError> {
    let IpAddr::V4(ip_v4_addr) = desired_addr else {
        return Err(CarbideError::internal(
            "IPv6 not supported for DPA overlay".to_string(),
        ));
    };

    let relay_addr = get_relay_from_desired(ip_v4_addr);

    let prefix = format!("{relay_addr}/31");

    dpa_if.overlay_ip = Some(desired_addr);

    db::dpa_interface::update_ip(dpa_if.clone(), false, txn).await?;

    Ok(Some(Response::new(rpc::DhcpRecord {
        machine_id: Some(dpa_if.get_machine_id().into()),
        machine_interface_id: None,
        segment_id: None,
        subdomain_id: None,
        address: desired_addr.to_string(),
        mac_address: macaddr.to_string(),
        booturl: None,
        last_invalidation_time: None,
        gateway: Some(relay_addr.to_string()),
        mtu: SPX_MTU,
        fqdn: String::new(),
        prefix,
        ntp_servers: filter_ipv4_ntp_strings(ntp_servers),
        dns_servers: vec![],
    })))
}

// DPA is asking for an underlay IP address. The underlay IP
// address is just the relay address with the LSB toggled.
async fn handle_underlay_from_dpa(
    txn: &mut PgConnection,
    dpa_if: &mut DpaInterface,
    macaddr: MacAddress,
    relay_address: String,
    ntp_servers: &[IpAddr],
) -> Result<Option<Response<rpc::DhcpRecord>>, CarbideError> {
    // The relay address and the mac address should differ only in bit 0
    let relay_addr = relay_address.parse::<Ipv4Addr>()?;

    let ip_u32 = u32::from(relay_addr);

    let retaddr = ip_u32 ^ 1;

    let ret_addr = Ipv4Addr::from(retaddr);

    let prefix = format!("{relay_addr}/31");

    dpa_if.underlay_ip = Some(IpAddr::from(ret_addr));

    db::dpa_interface::update_ip(dpa_if.clone(), true, txn).await?;

    Ok(Some(Response::new(rpc::DhcpRecord {
        machine_id: Some(dpa_if.get_machine_id().into()),
        machine_interface_id: None,
        segment_id: None,
        subdomain_id: None,
        address: ret_addr.to_string(),
        mac_address: macaddr.to_string(),
        booturl: None,
        last_invalidation_time: None,
        gateway: Some(relay_address),
        mtu: SPX_MTU,
        fqdn: String::new(),
        prefix,
        ntp_servers: filter_ipv4_ntp_strings(ntp_servers),
        dns_servers: vec![],
    })))
}

// See if this is a underlay/overlay IP allocation request
// from a DPA. If the specified macaddr belongs to any DPA
// object, we know it's a request from a DPA. And the presence
// of desired ip (option 50) means it's overlay request, and
// the absence of option 50 means it's an underlay request.
async fn handle_dhcp_from_dpa(
    api: &Api,
    txn: &mut PgConnection,
    macaddr: MacAddress,
    relay_address: String,
    desired_address: Option<IpAddr>,
) -> Result<Option<Response<rpc::DhcpRecord>>, CarbideError> {
    if !api.runtime_config.is_ewethers_enabled() {
        return Ok(None);
    }

    let mut dpa_ifs = db::dpa_interface::find_by_mac_addr(&mut *txn, &macaddr).await?;

    if dpa_ifs.len() != 1 {
        // If the MAC address does not belong to any DPA object, len will be 0.
        // Log cases where len is neither 0 nor 1.
        if !dpa_ifs.is_empty() {
            tracing::error!(
                mac_address = %macaddr,
                dpa_interface_count = dpa_ifs.len(),
                "Unexpected number of DPA interfaces found",
            );
        }
        return Ok(None);
    }

    let mut dpa_if = dpa_ifs.remove(0);

    if let Some(addr) = desired_address {
        return handle_overlay_from_dpa(
            txn,
            &mut dpa_if,
            macaddr,
            addr,
            &api.runtime_config.ntp_servers,
        )
        .await;
    }

    handle_underlay_from_dpa(
        txn,
        &mut dpa_if,
        macaddr,
        relay_address,
        &api.runtime_config.ntp_servers,
    )
    .await
}

/// Tenant DHCP values for a zero-DPU host's instance; empty unless they apply.
async fn zero_dpu_dhcp_overrides(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> Result<DhcpOverrides, CarbideError> {
    // DHCP worked before tenant values existed, so an unreadable snapshot only drops them.
    let snapshot = match db::managed_host::load_snapshot(&mut *txn, machine_id, Default::default())
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(%machine_id, %error, "Could not load host snapshot; serving NICo's DHCP values");
            return Ok(DhcpOverrides::default());
        }
    };
    // Without DPUs the host has no admin or tenant network overlay, so only the instance counts.
    let Some(instance) = snapshot
        .as_ref()
        .filter(|snapshot| snapshot.instance_uses_tenant_dhcp_options())
        .and_then(|snapshot| snapshot.instance.as_ref())
    else {
        return Ok(DhcpOverrides::default());
    };
    let OperatingSystemVariant::External(set_id) = instance.config.os.variant else {
        return Ok(DhcpOverrides::default());
    };
    Ok(db::dhcp_option_set::find_by_ids(
        &mut *txn,
        std::slice::from_ref(&set_id),
        Some(&instance.config.tenant.tenant_organization_id),
        false,
    )
    .await?
    .pop()
    .map(|set| DhcpOverrides::from(&set.options))
    .unwrap_or_default())
}

/// Copies the requested family's tenant DHCP values into the Kea record.
fn apply_dhcp_overrides(
    record: &mut rpc::DhcpRecord,
    overrides: &DhcpOverrides,
    family: IpAddressFamily,
) {
    match family {
        IpAddressFamily::Ipv4 => {
            record.booturl = overrides.boot_url_v4.clone();
            record.dns_servers = overrides
                .dns_servers_v4
                .iter()
                .map(ToString::to_string)
                .collect();
        }
        IpAddressFamily::Ipv6 => {
            record.booturl = overrides.boot_url_v6.clone();
            record.dns_servers = overrides
                .dns_servers_v6
                .iter()
                .map(ToString::to_string)
                .collect();
        }
    }
}

pub(crate) async fn discover_dhcp(
    api: &Api,
    request: Request<rpc::DhcpDiscovery>,
) -> Result<Response<rpc::DhcpRecord>, CarbideError> {
    // Admission permit BEFORE the first transaction: the interface/address
    // lookups below can wait on segment advisory locks, so a waiter here
    // pins a pool connection exactly like the allocation path does.
    let _admin_admission = db::machine_interface::admin_lock_admission().await;
    let mut txn = api.txn_begin().await?;

    let rpc::DhcpDiscovery {
        mac_address,
        relay_address,
        link_address,
        vendor_string,
        desired_address,
        address_family,
        message_kind,
        duid,
        ..
    } = request.into_inner();

    // Select the segment lookup key once. DHCPv6 uses Relay-Forward link-address
    // when present, so all segment lookups and predicted promotion use this value.
    let address_to_use_for_dhcp = link_address.as_ref().unwrap_or(&relay_address);
    let parsed_relay: IpAddr = address_to_use_for_dhcp.parse()?;
    let (address_family, message_kind) = parse_discovery_protocol(
        address_family,
        message_kind,
        parsed_relay.address_family(),
        duid.as_deref(),
    )?;
    let is_v6_observation = address_family == IpAddressFamily::Ipv6
        && message_kind == Some(DhcpMessageKind::V6InfoRequest);
    let mut expected_interface: Option<ExpectedInterface> = None;
    // `host_primary_declaration` is intentionally Host-only. A DPU OS
    // interface is always primary, while DPU and Host BMC interfaces are never
    // primary; api-db derives those values from the matched interface role.
    let mut host_primary_declaration: Option<bool> = None;

    let parsed_mac: MacAddress = mac_address.parse()?;

    // If DHCP is suppressed for this BMC MAC, acknowledge and refuse.
    // The decommission workflow polls acknowledged_at to confirm the BMC
    // DHCP client has returned to the INIT state.
    if db::bmc_suppression::acknowledge(
        &mut txn,
        parsed_mac,
        model::bmc_suppression::BmcSuppressionSubsystem::Dhcp,
    )
    .await?
    {
        txn.commit().await?;
        return Err(CarbideError::FailedPrecondition(format!(
            "dhcp suppressed for bmc mac {parsed_mac}"
        )));
    }

    let mut predicted_interface_for_observation = None;

    let desired_address_ip: Option<IpAddr> = if is_v6_observation {
        None
    } else {
        desired_address.map(|addr| addr.parse()).transpose()?
    };

    let mut existing_machine_id =
        db::machine::find_existing_machine(&mut txn, parsed_mac, parsed_relay).await?;
    if let Some(machine_id) = existing_machine_id {
        crate::api::log_machine_id(&machine_id);
    }
    let predicted_interface = if existing_machine_id.is_none() {
        db::predicted_machine_interface::find_by_mac_address(&mut txn, parsed_mac).await?
    } else {
        None
    };

    // DPA uses its own IPv4 calculation with u32 arithmetic and /31 links,
    // rather than ExpectedMachine allocation. IPv6 must skip this path.
    if existing_machine_id.is_none()
        && predicted_interface.is_none()
        && address_family == IpAddressFamily::Ipv4
        && let Some(response) =
            handle_dhcp_from_dpa(api, &mut txn, parsed_mac, relay_address, desired_address_ip)
                .await?
    {
        txn.commit().await?;
        return Ok(response);
    }

    let interfaces = db::machine_interface::find_by_mac_address(&mut txn, parsed_mac).await?;
    let initial_family_allocation = match interfaces.first() {
        Some(interface) => {
            db::machine_interface::can_apply_expected_allocation(
                &mut txn,
                interface.id,
                address_family,
            )
            .await?
        }
        None => true,
    };

    // ExpectedMachine updates lock the owning row before allocation. Keep
    // that order before acquiring the segment and interface locks below.
    let expected = if initial_family_allocation || existing_machine_id.is_none() {
        expected_machine::find_for_dhcp(&mut txn, parsed_mac).await?
    } else {
        None
    };
    // Association does not initialize an address family. A known machine may
    // still need current configuration for its first IPv6 allocation.
    if let Some(expected) = expected.as_ref() {
        expected_interface = expected.interface_for_initial_allocation(parsed_mac, address_family);
        if let Some(interface) = expected_interface.as_ref()
            && interface.role.is_host()
            && let Some(primary_mac) = expected.data.declared_primary_mac()
        {
            host_primary_declaration = Some(primary_mac == parsed_mac);
        }
    }
    let expected_fixed_ip = expected_interface
        .as_ref()
        .filter(|_| initial_family_allocation)
        .and_then(|interface| interface.fixed_ip)
        .filter(|address| address.is_address_family(address_family));

    let explicit_fixed_policy = expected_interface.as_ref().is_some_and(|interface| {
        expected
            .as_ref()
            .is_some_and(|machine| machine.has_explicit_fixed_policy(interface))
    });
    let allocation_policy = expected_interface
        .as_ref()
        .and_then(|interface| interface.ip_allocation);
    // Include active markers: teardown can park the address after this read,
    // even when the earlier interface snapshot had an initialized family.
    // The inventory row lock orders this read after other DHCP policy decisions.
    let reservation_address = if explicit_fixed_policy || allocation_policy.is_some() {
        db::machine_interface_address::find_reserved_for_mac_family(
            &mut txn,
            parsed_mac,
            address_family,
        )
        .await?
    } else {
        None
    };
    let reservation_reply_required = !is_v6_observation
        && (allocation_policy == Some(ExpectedInterfaceIpAllocation::Preserved)
            || (reservation_address.is_some()
                && (explicit_fixed_policy
                    || matches!(
                        allocation_policy,
                        Some(
                            ExpectedInterfaceIpAllocation::Dynamic
                                | ExpectedInterfaceIpAllocation::Retained
                        )
                    ))));

    // Promotion and expected-interface reconciliation can update interface
    // rows before address allocation. Take the allocator locks first, including
    // relay candidates that a concurrent first DHCP request may have selected.
    // INFO_REQUEST needs allocator locks only for prediction promotion or
    // first-time Fixed preallocation.
    let locked_segment_ids = if !is_v6_observation
        || predicted_interface.is_some()
        || expected_fixed_ip.is_some()
    {
        let mut segment_ids =
            db::network_segment::for_relay_all(&mut txn, std::slice::from_ref(&parsed_relay))
                .await?
                .into_iter()
                .map(|segment| segment.id)
                .collect::<Vec<_>>();
        segment_ids.extend(
            db::machine_interface::find_by_mac_address(&mut txn, parsed_mac)
                .await?
                .into_iter()
                .map(|interface| interface.segment_id),
        );
        if let Some(address) = expected_fixed_ip {
            segment_ids.push(
                db::network_segment::for_static_address(&mut txn, address)
                    .await?
                    .id,
            );
        }
        if predicted_interface.is_some() {
            // Primary-interface changes also participate in admin-address
            // reconciliation. Acquire that lock set in the same sorted pass.
            segment_ids.extend(
                db::network_segment::list_segment_ids(&mut txn, Some(NetworkSegmentType::Admin))
                    .await?,
            );
        }
        if address_family == IpAddressFamily::Ipv4
            && predicted_interface.is_none()
            && expected_fixed_ip.is_none()
        {
            // DHCPv4 creation filters out IPv6 prefixes before allocation, so
            // it needs only shared locks. Fixed preallocation and prediction
            // promotion require exclusive locks from the start.
            db::machine_interface::lock_network_segments_shared(&mut txn, &segment_ids).await?;
        } else {
            db::machine_interface::lock_network_segments_exclusive(&mut txn, &segment_ids).await?;
        }
        segment_ids
    } else {
        Vec::new()
    };

    if !is_v6_observation
        && !initial_family_allocation
        && explicit_fixed_policy
        && expected_interface
            .as_ref()
            .and_then(|interface| interface.fixed_ip)
            .is_some_and(|address| address.is_address_family(address_family))
    {
        // Keep the lifetime that suppressed Fixed preallocation locked through
        // DHCP. Teardown needs this same row lock, even for an unmarked address.
        for interface in &interfaces {
            match db::machine_interface::lock_for_address_assignment(&mut txn, interface.id).await {
                Ok(segment_id) if locked_segment_ids.contains(&segment_id) => {}
                Ok(_) | Err(db::DatabaseError::FindOneReturnedNoResultsError(_)) => {
                    // The destination was not necessarily in our lock set.
                    // A new request can use the ordinary Fixed path safely.
                    return Err(CarbideError::FailedPrecondition(format!(
                        "interface for MAC {parsed_mac} changed during DHCP allocation; retry to apply its fixed address",
                    )));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    if expected_fixed_ip.is_some()
        // An observation cannot supersede an earlier lifetime's reservation.
        // Ordinary Fixed preallocation keeps its existing INFO_REQUEST behavior.
        && !(is_v6_observation && explicit_fixed_policy && reservation_address.is_some())
        && let Some(interface) = expected_interface.as_ref()
    {
        db::machine_interface::preallocate_expected_machine_interface(
            &mut txn,
            interface,
            expected
                .as_ref()
                .filter(|machine| machine.has_explicit_fixed_policy(interface))
                .map(|machine| machine.bmc_mac_address),
            api.runtime_config.retained_boot_interface_window,
        )
        .await?;
    } else if expected.is_none()
        && existing_machine_id.is_none()
        && predicted_interface.is_none()
        && let Some(switch) =
            db::expected_switch::find_by_nvos_mac_address(&mut txn, parsed_mac).await?
        && let Some(address) = switch.nvos_ip_address
        && address.is_address_family(address_family)
    {
        db::machine_interface::preallocate_machine_interface(
            &mut txn,
            parsed_mac,
            address,
            api.runtime_config.retained_boot_interface_window,
        )
        .await?;
    }

    if let Some(predicted_interface) = predicted_interface {
        if is_v6_observation {
            predicted_interface_for_observation = Some(predicted_interface);
        } else {
            machine_interface::move_predicted_machine_interface_to_machine(
                &mut txn,
                &predicted_interface,
                parsed_relay,
                api.runtime_config.retained_boot_interface_window,
                &locked_segment_ids,
            )
            .await?;
            existing_machine_id = Some(predicted_interface.machine_id);
        }
    }
    if is_v6_observation {
        let network_segments = db::machine_interface::network_segments_for_dhcp_relays(
            &mut txn,
            std::slice::from_ref(&parsed_relay),
            expected_interface
                .as_ref()
                .filter(|_| initial_family_allocation),
        )
        .await?;
        let exact_link_address_match = |segment: &NetworkSegment| {
            segment
                .prefixes
                .iter()
                .any(|prefix| prefix.dhcpv6_link_address == Some(parsed_relay))
        };
        let reserved_segment = |segment: &NetworkSegment| {
            segment.config.allocation_strategy == AllocationStrategy::Reserved
        };

        // Exact DHCPv6 link-address matches are authoritative. Only prefer
        // reserved segments within that exact-match subset; prefix candidates
        // are fallback routing context.
        let segment = network_segments
            .iter()
            .filter(|&segment| exact_link_address_match(segment))
            .find(|&segment| reserved_segment(segment))
            .or_else(|| {
                network_segments
                    .iter()
                    .find(|&segment| exact_link_address_match(segment))
            })
            .or_else(|| {
                // Prefix-overlap routing is intentionally not resolved here. If
                // no exact DHCPv6 link-address match exists, prefer a reserved
                // candidate so anonymous INFO_REQUESTs can receive options-only
                // metadata instead of creating an observed row on an ambiguous
                // dynamic prefix.
                network_segments
                    .iter()
                    .find(|&segment| reserved_segment(segment))
            })
            .or_else(|| network_segments.first())
            .ok_or_else(|| {
                CarbideError::FailedPrecondition(format!(
                    "no network segment defined for DHCPv6 relay address {parsed_relay}"
                ))
            })?;
        ensure_dhcpv6_enabled(segment)?;

        if let Some(expected) = expected.as_ref() {
            // An IPv6 observation also pins the interface used by IPv4.
            // Check each pending Fixed replacement before creating that row.
            for family in [IpAddressFamily::Ipv4, IpAddressFamily::Ipv6] {
                let Some(declaration) =
                    expected.interface_for_initial_allocation(parsed_mac, family)
                else {
                    continue;
                };
                let Some(address) = declaration
                    .fixed_ip
                    .filter(|ip| ip.is_address_family(family))
                else {
                    continue;
                };
                if !expected.has_explicit_fixed_policy(&declaration)
                    || db::machine_interface_address::find_reserved_for_mac_family(
                        &mut txn, parsed_mac, family,
                    )
                    .await?
                    .is_none()
                {
                    continue;
                }
                if let Some(interface) = interfaces.first()
                    && !db::machine_interface::can_apply_expected_allocation(
                        &mut txn,
                        interface.id,
                        family,
                    )
                    .await?
                {
                    continue;
                }
                if db::network_segment::for_static_address(&mut txn, address)
                    .await?
                    .id
                    != segment.id
                {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "DHCPv6 options request for MAC {parsed_mac} reached segment {}, not the destination of fixed address {address}; retry on the configured network",
                        segment.id,
                    )));
                }
            }
        }

        let interfaces = db::machine_interface::find_by_mac_address(&mut txn, parsed_mac).await?;
        let has_cross_segment_interface = interfaces
            .iter()
            .any(|interface| interface.segment_id != segment.id);
        if has_cross_segment_interface {
            // Do not turn a wrong-segment known MAC into config-only success.
            // Fall through so the existing global MAC guard rejects or handles
            // static-assignment moves exactly as IPv4/stateful DHCP does.
            tracing::debug!(
                client_mac_address = %parsed_mac,
                network_segment_id = %segment.id,
                "DHCPv6 options request will use global MAC segment reconciliation"
            );
        } else if segment.config.allocation_strategy == AllocationStrategy::Reserved
            && interfaces.is_empty()
            && predicted_interface_for_observation.is_none()
        {
            // Reserved requests without an existing or predicted interface can
            // receive segment options without creating an observed row. Known
            // or predicted interfaces must continue through common safety
            // checks and DHCP bookkeeping.
            let record = options_only_dhcpv6_record_from_segment(
                &mut txn,
                parsed_mac,
                segment,
                &api.runtime_config.ntp_servers,
            )
            .await?;
            txn.commit().await?;
            return Ok(Response::new(record));
        }
    }

    if is_v6_observation && predicted_interface_for_observation.is_some() {
        let interfaces = db::machine_interface::find_by_mac_address(&mut txn, parsed_mac).await?;
        if interfaces.is_empty()
            && let Some(predicted_interface) = predicted_interface_for_observation.take()
        {
            // Reserved segments reject anonymous observed-row creation, but a
            // prediction is explicit host identity. Promote it before the observed
            // helper so the common safety checks and DHCP bookkeeping still run.
            machine_interface::move_predicted_machine_interface_to_machine(
                &mut txn,
                &predicted_interface,
                parsed_relay,
                api.runtime_config.retained_boot_interface_window,
                &locked_segment_ids,
            )
            .await?;
        }
    }

    let mut machine_interface = if is_v6_observation {
        // INFORMATION-REQUEST observes identity only; it must not consume a DHCP lease.
        db::machine_interface::find_or_create_observed_machine_interface(
            &mut txn,
            existing_machine_id,
            parsed_mac,
            std::slice::from_ref(&parsed_relay),
            expected_interface.clone(),
            host_primary_declaration,
            api.runtime_config.retained_boot_interface_window,
        )
        .await?
    } else {
        // First-contact stateful DHCP needs candidate-segment fallback, but only
        // for the requested address family.
        db::machine_interface::find_or_create_machine_interface_for_family(
            &mut txn,
            existing_machine_id,
            parsed_mac,
            std::slice::from_ref(&parsed_relay),
            machine_interface::FindOrCreateMachineInterfaceOptions {
                expected_interface: expected_interface.clone(),
                is_primary: host_primary_declaration,
                retained_window: api.runtime_config.retained_boot_interface_window,
            },
            address_family,
            &locked_segment_ids,
        )
        .await
        .map_err(|error| {
            // Selection may reject a relay/type before restoration reads the
            // parked row. Retain the error kind and identify what stays reserved.
            let Some(address) = reservation_address else {
                return error;
            };
            match error {
                db::DatabaseError::FailedPrecondition(message) => {
                    db::DatabaseError::FailedPrecondition(format!(
                        "reserved address {address} for MAC {parsed_mac}: {message}"
                    ))
                }
                db::DatabaseError::InvalidArgument(message) => db::DatabaseError::InvalidArgument(
                    format!("reserved address {address} for MAC {parsed_mac}: {message}"),
                ),
                other => other,
            }
        })?
    };

    if let Some(predicted_interface) = predicted_interface_for_observation {
        machine_interface::move_predicted_machine_interface_to_machine(
            &mut txn,
            &predicted_interface,
            parsed_relay,
            api.runtime_config.retained_boot_interface_window,
            &locked_segment_ids,
        )
        .await?;
        machine_interface = db::machine_interface::find_one(&mut txn, machine_interface.id).await?;
    }

    if let Some(machine_id) = machine_interface.machine_id {
        crate::api::log_machine_id(&machine_id);
    }
    if machine_interface.interface_type == InterfaceType::Bmc {
        trace_propagation::MachineTraceAttributes {
            bmc_ip: machine_interface
                .addresses
                .iter()
                .copied()
                .find(|ip| match address_family {
                    IpAddressFamily::Ipv4 => ip.is_ipv4(),
                    IpAddressFamily::Ipv6 => ip.is_ipv6(),
                }),
            ..Default::default()
        }
        .record_on(&tracing::Span::current());
    }

    // Use the interface's actual segment, not only relay context, so
    // dormant admin interfaces cannot keep serving stale DHCP leases.
    let segment = db::network_segment::find_by(
        &mut txn,
        db::ObjectColumnFilter::One(db::network_segment::IdColumn, &machine_interface.segment_id),
        NetworkSegmentSearchConfig::default(),
    )
    .await?
    .pop()
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "network_segment",
        id: machine_interface.segment_id.to_string(),
    })?;

    if address_family == IpAddressFamily::Ipv6 {
        ensure_dhcpv6_enabled(&segment)?;
    }

    // Only DPU-backed host admin links are dormant when non-primary. Other non-primary admin
    // interfaces can be valid operator-declared host NICs and must still be allowed to DHCP.
    let is_dpu_backed_host_admin_interface = machine_interface.attached_dpu_machine_id.is_some()
        && machine_interface.attached_dpu_machine_id.map(Into::into)
            != machine_interface.machine_id;
    if is_dpu_backed_host_admin_interface
        && !machine_interface.primary_interface
        && segment.config.segment_type == NetworkSegmentType::Admin
    {
        return Err(CarbideError::FailedPrecondition(format!(
            "DHCP request received on dormant non-primary admin interface {}. ignoring",
            machine_interface.id
        )));
    }

    if is_v6_observation {
        v6::infer_slaac_eui64_address(&mut txn, machine_interface.id, &segment, &parsed_mac)
            .await?;
    } else {
        ensure_dhcp_address_for_family(
            &mut txn,
            &machine_interface,
            &segment,
            parsed_mac,
            address_family,
            &locked_segment_ids,
            expected_interface.as_ref(),
        )
        .await?;
    }

    let mut dhcp_overrides = DhcpOverrides::default();
    if machine_interface.interface_type != InterfaceType::Bmc
        && let Some(machine_id) = machine_interface.machine_id
        && machine_id.machine_type().is_host()
        && let Some(instance_id) =
            db::instance::find_id_by_machine_id(&mut txn, &machine_id).await?
    {
        // An instance is associated with this host. If the host has DPUs,
        // the DPUs proxy DHCP on its behalf, so we reject the host's direct
        // DHCP request. Zero-DPU hosts have no such intermediary, so let
        // their DHCP proceed.
        let host_machine_id = HostMachineId::try_from(machine_id)?;
        let dpus = db::machine::find_dpus_by_host_machine_id(&mut txn, &host_machine_id).await?;
        if !dpus.is_empty() {
            return Err(CarbideError::internal(format!(
                "DHCP request received for instance: {instance_id}. ignoring"
            )));
        }
        dhcp_overrides = zero_dpu_dhcp_overrides(&mut txn, &machine_id).await?;
    }

    // Lock the parent before inserting vendor rows. Otherwise a request that
    // already locked the interface can wait for a vendor insertion whose
    // foreign-key check is itself waiting for that interface.
    db::machine_interface::update_last_dhcp(&mut txn, machine_interface.id, None).await?;

    // Save vendor string, this is allowed to fail due to dhcp happening more than once on the same machine/vendor string
    if let Some(vendor) = vendor_string {
        let res = db::dhcp_entry::persist(
            DhcpEntry {
                machine_interface_id: machine_interface.id,
                vendor_string: vendor,
            },
            &mut txn,
        )
        .await;
        match res {
            Ok(()) => {} // do nothing on ok result
            Err(error) => {
                tracing::error!(%error, "Could not persist dhcp entry")
            } // This should not fail the discover call, dhcp happens many times
        }
    }

    let options_only_record = if is_v6_observation {
        machine_interface = db::machine_interface::find_one(&mut txn, machine_interface.id).await?;
        Some(
            options_only_dhcpv6_record_from_interface(
                &mut txn,
                &machine_interface,
                &segment,
                &api.runtime_config.ntp_servers,
            )
            .await?,
        )
    } else {
        None
    };

    let missing_record = || CarbideError::NotFoundError {
        kind: "DHCP record",
        id: format!(
            "{parsed_mac} (segment {}, {:?})",
            machine_interface.segment_id, address_family
        ),
    };
    // A legacy external Fixed BMC address has no DHCP record. Its successful
    // preallocation still commits, just as it does through inventory writes;
    // a managed reservation change requires a usable DHCP record before commit.
    let reserved_record = if reservation_reply_required
        && !(explicit_fixed_policy
            && segment.config.name == db::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME)
    {
        Some(
            db::dhcp_record::find_by_mac_address(
                &mut txn,
                &parsed_mac,
                &machine_interface.segment_id,
                address_family,
            )
            .await?
            .ok_or_else(missing_record)?,
        )
    } else {
        None
    };
    txn.commit().await?;

    if let Some(mut record) = options_only_record {
        apply_dhcp_overrides(&mut record, &dhcp_overrides, address_family);
        return Ok(Response::new(record));
    }

    let record = match reserved_record {
        Some(record) => record,
        None => db::dhcp_record::find_by_mac_address(
            api.pg_pool(),
            &parsed_mac,
            &machine_interface.segment_id,
            address_family,
        )
        .await?
        .ok_or_else(missing_record)?,
    };
    let mut record: rpc::DhcpRecord = record.into();

    record.ntp_servers = filter_ipv4_ntp_strings(&api.runtime_config.ntp_servers);
    apply_dhcp_overrides(&mut record, &dhcp_overrides, address_family);

    Ok(Response::new(record))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::switch::SwitchId;
    use db::TransactionVending as _;
    use model::machine_interface_address::InterfaceAssociationType;

    use super::*;
    use crate::test_support::network_segment::FIXTURE_UNDERLAY_NETWORK_SEGMENT_GATEWAY;

    /// DHCP reads the interface before it locks the row. A cleanup that releases
    /// the owner in between must not let an undeclared MAC skip the expected-device
    /// check, so the check reads ownership from the locked row.
    #[crate::sqlx_test]
    async fn checks_expected_device_against_locked_interface(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let env = crate::tests::create_test_env(pool.clone()).await;
        let relay = FIXTURE_UNDERLAY_NETWORK_SEGMENT_GATEWAY.ip();
        let mac: MacAddress = "7A:7B:7C:7D:7E:5C".parse()?;

        let lease = discover_dhcp(
            &env.api,
            rpc::DhcpDiscovery::builder(mac, relay).tonic_request(),
        )
        .await?
        .into_inner();
        let underlay_segment = lease
            .segment_id
            .expect("the lease should name the underlay segment");
        let interface_id = lease
            .machine_interface_id
            .expect("the lease should name its interface");

        // The segment starts ignoring unexpected devices and the lease is released.
        let mut txn = pool.txn_begin().await?;
        sqlx::query("UPDATE network_segments SET ignore_unexpected_devices = true WHERE id = $1")
            .bind(underlay_segment)
            .execute(&mut *txn)
            .await?;
        let released = db::machine_interface_address::delete_by_interface_family(
            &mut txn,
            interface_id,
            IpAddressFamily::Ipv4,
            AllocationType::Dhcp,
        )
        .await?;
        assert!(released);
        txn.commit().await?;

        // The snapshot still shows the owner that the cleanup removed.
        let mut stale_interface = db::machine_interface::find_one(&pool, interface_id).await?;
        stale_interface.association_type = Some(InterfaceAssociationType::Switch);
        stale_interface.switch_id = Some(SwitchId::from(uuid::Uuid::new_v4()));

        let mut txn = pool.txn_begin().await?;
        let segment = db::network_segment::find_by(
            txn.as_mut(),
            db::ObjectColumnFilter::One(db::network_segment::IdColumn, &underlay_segment),
            NetworkSegmentSearchConfig::default(),
        )
        .await?
        .remove(0);
        let error = ensure_dhcp_address_for_family(
            &mut txn,
            &stale_interface,
            &segment,
            mac,
            IpAddressFamily::Ipv4,
            &[underlay_segment],
            None,
        )
        .await
        .expect_err("a stale owner must not skip the expected-device check");
        let status = tonic::Status::from(error);
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert!(status.message().contains("ignores unexpected devices"));
        txn.rollback().await?;

        Ok(())
    }
}
