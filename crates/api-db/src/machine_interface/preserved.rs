/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! First-allocation decisions for MAC-owned addresses. The address table owns
//! storage and teardown; this module checks the DHCP destination before those
//! helpers can restore or release a parked row.

use std::net::IpAddr;

use carbide_network::ip::{IdentifyAddressFamily, IpAddressFamily};
use carbide_uuid::machine::MachineInterfaceId;
use carbide_uuid::network::NetworkSegmentId;
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use model::allocation_type::AllocationType;
use model::expected_machine::{ExpectedInterface, ExpectedInterfaceIpAllocation};
use model::machine::MachineInterfaceSnapshot;
use model::machine_interface::InterfaceType;
use model::network_prefix::NetworkPrefix;
use model::network_segment::{NetworkSegment, NetworkSegmentType};
use sqlx::PgConnection;

use crate::{DatabaseError, DatabaseResult, machine_interface_address};

/// Work to perform in the same transaction as this family's first assignment.
#[derive(Clone, Copy)]
pub(super) enum DhcpReservation {
    Unchanged,
    Learn,
    Restore(IpAddr),
    Release(IpAddr),
}

impl DhcpReservation {
    /// Only explicit policy can change parked ownership. Fixed supersession
    /// belongs to preallocation, where its requested address is known.
    /// `txn` retains the lock on `mac_address`'s parked `family` through the
    /// assignment selected by `policy`; omission leaves ownership unchanged.
    pub(super) async fn for_policy(
        txn: &mut PgConnection,
        mac_address: MacAddress,
        family: IpAddressFamily,
        policy: Option<ExpectedInterfaceIpAllocation>,
    ) -> DatabaseResult<Self> {
        use ExpectedInterfaceIpAllocation::{Dynamic, Preserved, Retained};
        if !matches!(policy, Some(Preserved | Dynamic | Retained)) {
            return Ok(Self::Unchanged);
        }
        let parked =
            machine_interface_address::lock_parked_address(txn, mac_address, family).await?;
        Ok(match (policy, parked) {
            (Some(Preserved), Some(address)) => Self::Restore(address),
            (Some(Preserved), None) => Self::Learn,
            (_, Some(address)) => Self::Release(address),
            (_, None) => Self::Unchanged,
        })
    }

    /// The earlier lifetime's address, when this decision restores one.
    pub(super) fn restored_address(self) -> Option<IpAddr> {
        match self {
            Self::Restore(address) => Some(address),
            _ => None,
        }
    }

    /// A reservation is not permission to move across address spaces or use a
    /// removed prefix. Restoring a Static address does not require it to remain
    /// within the dynamic pool, but it must still belong to a live prefix.
    /// `segment` is the selected, locked destination; `mac_address` identifies
    /// the owner in rejection diagnostics.
    pub(super) fn validate_segment(
        self,
        segment: &NetworkSegment,
        mac_address: MacAddress,
    ) -> DatabaseResult<()> {
        if matches!(self, Self::Unchanged) {
            return Ok(());
        }
        let reservation = match self {
            Self::Restore(address) | Self::Release(address) => {
                format!("reserved address {address} for MAC {mac_address}")
            }
            _ => format!("MAC reservation for {mac_address}"),
        };
        if segment.config.segment_type == NetworkSegmentType::Tenant {
            return Err(DatabaseError::FailedPrecondition(format!(
                "{reservation} cannot use Tenant segment {}",
                segment.id,
            )));
        }
        if segment.is_marked_as_deleted() {
            return Err(DatabaseError::FailedPrecondition(format!(
                "{reservation} cannot use deleted segment {}",
                segment.id,
            )));
        }
        if let Self::Restore(address) = self
            && !segment
                .prefixes
                .iter()
                .any(|prefix| prefix.prefix.contains(address))
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "reserved address {address} for MAC {mac_address} does not belong to segment {}",
                segment.id,
            )));
        }
        if let Self::Restore(address) = self {
            validate_host_address(segment, address)?;
        }
        Ok(())
    }

    /// Release only the locked family, retaining the sibling and all active
    /// rows. The caller must roll back if the new assignment cannot complete.
    /// `txn` owns that assignment and `mac_address` owns the locked reservation.
    pub(super) async fn release(
        self,
        txn: &mut PgConnection,
        mac_address: MacAddress,
    ) -> DatabaseResult<()> {
        if let Self::Release(address) = self {
            machine_interface_address::release_reserved(txn, Some(mac_address), Some(address))
                .await?;
        }
        Ok(())
    }

    /// Attach the locked reservation for `mac_address` to `interface_id` in
    /// `txn`, retaining the marker for its next deletion.
    pub(super) async fn restore(
        self,
        txn: &mut PgConnection,
        interface_id: MachineInterfaceId,
        mac_address: MacAddress,
    ) -> DatabaseResult<()> {
        if let Self::Restore(address) = self {
            let restored = machine_interface_address::restore_reserved(
                txn,
                interface_id,
                mac_address,
                address.address_family(),
            )
            .await?;
            if restored != Some(address) {
                return Err(DatabaseError::FailedPrecondition(format!(
                    "reserved address {address} changed while restoring interface {interface_id}",
                )));
            }
        }
        Ok(())
    }

    /// Mark `interface_id`'s newly learned `family` in the allocation's `txn`.
    /// Restores and other policies have no new marker to write.
    pub(super) async fn mark(
        self,
        txn: &mut PgConnection,
        interface_id: MachineInterfaceId,
        family: IpAddressFamily,
    ) -> DatabaseResult<()> {
        if matches!(self, Self::Learn)
            && !machine_interface_address::mark_reserved(txn, interface_id, family).await?
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "no learned {family:?} address to preserve for interface {interface_id}",
            )));
        }
        Ok(())
    }
}

/// Reject an address that now serves the subnet itself. Reservations need not
/// remain inside the dynamic pool, but cannot be restored onto a gateway or SVI.
/// `segment` is refreshed under its allocator lock before checking `address`.
fn validate_host_address(segment: &NetworkSegment, address: IpAddr) -> DatabaseResult<()> {
    for prefix in &segment.prefixes {
        if let Some(reason) = reserved_host_address_reason(prefix, address) {
            return Err(DatabaseError::FailedPrecondition(format!(
                "cannot assign reserved address {address}: it is {reason} on segment {}",
                segment.id,
            )));
        }
    }
    Ok(())
}

/// Explain whether `address` is reserved by `prefix` rather than usable by a
/// host. Point-to-point links and host routes have no reserved subnet endpoints.
fn reserved_host_address_reason(prefix: &NetworkPrefix, address: IpAddr) -> Option<&'static str> {
    if prefix.gateway == Some(address) || prefix.svi_ip == Some(address) {
        return Some("a gateway or SVI");
    }
    match (prefix.prefix, address) {
        (IpNetwork::V4(network), IpAddr::V4(ip))
            if network.prefix() < 31 && (ip == network.network() || ip == network.broadcast()) =>
        {
            Some("the network or broadcast address")
        }
        (IpNetwork::V6(network), IpAddr::V6(ip))
            if network.prefix() < 127 && ip == network.network() =>
        {
            Some("the subnet-router anycast address")
        }
        _ => None,
    }
}

/// Release an earlier lifetime's reservation immediately before an explicit
/// Fixed assignment. `txn` must include that assignment so a failure restores
/// the reservation; `segment` is the already-resolved destination.
/// `mac_address` identifies the previous owner and `address` is the replacement.
/// `owner_bmc_mac` identifies the ExpectedMachine declaring the Fixed address;
/// it must still own the effective DHCP declaration when the reservation is locked.
/// Returns whether an address was released, so the caller can distinguish
/// reservation replacement from ordinary Fixed assignment.
///
/// Inventory batches can hold interface locks, so an allocator lock must not
/// wait here. Only a request with a parked reservation takes this lock or gains
/// this retryable failure. Tenant addresses remain in their own namespace.
pub async fn release_parked_for_fixed_address(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    address: IpAddr,
    segment: &NetworkSegment,
    owner_bmc_mac: MacAddress,
) -> DatabaseResult<bool> {
    if segment.config.segment_type == NetworkSegmentType::Tenant {
        return Ok(false);
    }
    let parked = machine_interface_address::find_reserved(&mut *txn, Some(mac_address), None)
        .await?
        .into_iter()
        .find(|reservation| {
            reservation
                .address
                .is_address_family(address.address_family())
        });
    let Some(parked) = parked else {
        return Ok(false);
    };
    if !super::try_lock_network_segment_exclusive(txn, segment.id).await? {
        return Err(DatabaseError::FailedPrecondition(format!(
            "cannot replace reserved address {} for MAC {mac_address}: network segment {} is in use; retry the fixed assignment",
            parked.address, segment.id,
        )));
    }
    let destination = crate::network_segment::for_static_address(&mut *txn, address).await?;
    if destination.id != segment.id || destination.is_marked_as_deleted() {
        return Err(DatabaseError::FailedPrecondition(format!(
            "cannot replace reserved address {} for MAC {mac_address}: destination segment {} changed; retry the fixed assignment",
            parked.address, segment.id,
        )));
    }
    validate_host_address(&destination, address)?;
    if let Some(parked) =
        machine_interface_address::lock_parked_address(txn, mac_address, address.address_family())
            .await?
    {
        // Deletion can park an active address after an inventory writer's early
        // ownership check. Validate again while release holds the parked row.
        crate::expected_machine::validate_fixed_address_owner(
            &mut *txn,
            owner_bmc_mac,
            mac_address,
            parked,
        )
        .await?;
        machine_interface_address::release_reserved(txn, Some(mac_address), Some(parked)).await?;
        return Ok(true);
    }
    Ok(false)
}

/// A DPU-backed Host link moves its IP to another MAC during failover, so its
/// `mac_address` cannot select Preserved. `txn` reads current inventory without
/// serializing a simultaneous inventory edit and topology adoption.
pub(super) async fn reject_preserved_host_admin_policy(
    txn: &mut PgConnection,
    mac_address: MacAddress,
) -> DatabaseResult<()> {
    let machines = crate::expected_machine::find_all_by_mac_address(txn, mac_address).await?;
    if machines.into_iter().any(|machine| {
        machine
            .data
            .interfaces
            .iter()
            .chain(std::iter::once(&machine.effective_host_bmc()))
            .any(|interface| {
                interface.mac_address == Some(mac_address)
                    && interface.ip_allocation == Some(ExpectedInterfaceIpAllocation::Preserved)
            })
    }) {
        return Err(DatabaseError::FailedPrecondition(format!(
            "host interface {mac_address} uses Preserved but is DPU-backed; select another allocation policy before discovery or address repair",
        )));
    }
    Ok(())
}

/// Refuse to adopt `mac_address` as a DPU-backed Host link if its policy or
/// learned address requires MAC ownership. `txn` must already hold the Admin
/// allocator locks; this check then locks the interface rows through adoption.
pub(super) async fn reject_preserved_host_admin_link(
    txn: &mut PgConnection,
    mac_address: MacAddress,
) -> DatabaseResult<()> {
    reject_preserved_host_admin_policy(txn, mac_address).await?;
    for interface in super::find_by_mac_address(&mut *txn, mac_address).await? {
        super::lock_for_address_assignment(txn, interface.id).await?;
        if let Some(reserved) =
            machine_interface_address::find_for_interface(&mut *txn, interface.id)
                .await?
                .into_iter()
                .find(|address| address.reserved_by_mac.is_some())
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "host interface {mac_address} has preserved address {} and cannot become a DPU-backed admin link; select a supported policy and delete the unassociated interface before retrying discovery; its address may remain reserved",
                reserved.address,
            )));
        }
    }
    Ok(())
}

/// Move an options-only observation to the stateful request's selected segment.
/// `interface` is already locked, and `locked_segments` contains the allocator
/// locks taken before it. Neither family may have initialized or been removed;
/// an earlier SLAAC observation is not a stateful allocation.
/// `relays` and `expected` select the destination for `family`; all movement and
/// removal of the old observation belong to the caller's `txn`.
pub(super) async fn relocate_observation(
    txn: &mut PgConnection,
    interface: &mut MachineInterfaceSnapshot,
    relays: &[IpAddr],
    expected: &ExpectedInterface,
    family: IpAddressFamily,
    locked_segments: Option<&[NetworkSegmentId]>,
) -> DatabaseResult<()> {
    let mut candidates =
        super::network_segments_for_dhcp_relays(&mut *txn, relays, Some(expected)).await?;
    let exact = super::exact_dhcpv6_link_address_segment_ids(&candidates, relays);
    if !exact.is_empty() {
        candidates.retain(|segment| exact.contains(&segment.id));
    }
    if candidates
        .iter()
        .any(|segment| segment.id == interface.segment_id)
    {
        return Ok(());
    }
    for family in [IpAddressFamily::Ipv4, IpAddressFamily::Ipv6] {
        if !super::can_apply_expected_allocation(&mut *txn, interface.id, family).await? {
            return Ok(());
        }
    }
    let reservation =
        DhcpReservation::for_policy(txn, interface.mac_address, family, expected.ip_allocation)
            .await?;
    let address = match reservation {
        DhcpReservation::Restore(address) | DhcpReservation::Release(address) => address,
        _ => {
            // Learning without an earlier reservation uses the ordinary segment
            // reconciliation, including the type selected by a DPU prediction.
            return Ok(());
        }
    };
    candidates.retain(|segment| {
        segment.prefixes.iter().any(|prefix| {
            prefix.prefix.is_address_family(family)
                && (reservation.restored_address().is_none() || prefix.prefix.contains(address))
        })
    });
    let [destination] = candidates.as_slice() else {
        return Err(DatabaseError::FailedPrecondition(format!(
            "cannot select a compatible segment for MAC {} and reserved address {address} from relay addresses {relays:?}",
            interface.mac_address,
        )));
    };
    reservation.validate_segment(destination, interface.mac_address)?;
    if locked_segments.is_none_or(|ids| !ids.contains(&destination.id)) {
        return Err(DatabaseError::FailedPrecondition(format!(
            "network segment {} was not locked before moving observation for MAC {}",
            destination.id, interface.mac_address,
        )));
    }
    relocate_observation_to_segment(txn, interface, destination).await
}

/// Move a locked options-only `interface` to the validated, allocator-locked
/// `destination` in `txn`. Both stateful families must still be uninitialized,
/// and an associated interface must retain its network type, except that a DPU
/// OS observation made before discovery may move to its discovered Underlay.
/// Shared by restoration and explicit replacement of a reservation.
pub(super) async fn relocate_observation_to_segment(
    txn: &mut PgConnection,
    interface: &mut MachineInterfaceSnapshot,
    destination: &NetworkSegment,
) -> DatabaseResult<()> {
    if interface.segment_id == destination.id {
        return Ok(());
    }
    for family in [IpAddressFamily::Ipv4, IpAddressFamily::Ipv6] {
        if !super::can_apply_expected_allocation(&mut *txn, interface.id, family).await? {
            return Ok(());
        }
    }
    if interface.machine_id.is_some() {
        let current = crate::network_segment::find_by(
            &mut *txn,
            crate::ObjectColumnFilter::One(crate::network_segment::IdColumn, &interface.segment_id),
            Default::default(),
        )
        .await?
        .pop()
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "network_segment",
            id: interface.segment_id.to_string(),
        })?;
        // OOB discovery associates an existing observation instead of creating
        // the Underlay prediction used when DHCP has not contacted us yet.
        // The observed relay must not override that discovered DPU OS identity.
        let required_type = if interface.interface_type == InterfaceType::Data
            && interface
                .machine_id
                .is_some_and(|id| id.machine_type().is_dpu())
        {
            NetworkSegmentType::Underlay
        } else {
            current.config.segment_type
        };
        if required_type != destination.config.segment_type {
            return Err(DatabaseError::FailedPrecondition(format!(
                "associated observation {} requires a {required_type} segment, not {}",
                interface.id, destination.config.segment_type,
            )));
        }
    }
    // Drop only the derived observation. A stateful family was ruled out above,
    // and this deletion deliberately does not record stateful removal history.
    machine_interface_address::delete_by_interface_family(
        txn,
        interface.id,
        IpAddressFamily::Ipv6,
        AllocationType::Slaac,
    )
    .await?;
    super::update_segment_id(
        txn,
        interface.id,
        destination.id,
        destination.config.subdomain_id,
    )
    .await?;
    *interface = super::find_one(txn, interface.id).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransactionVending as _;

    /// Restoration bypasses pool eligibility, not address-space or host-address
    /// validation. Each row protects a distinct reason to retain the reservation
    /// and report an error rather than attaching it to an invalid destination.
    #[crate::sqlx_test]
    async fn preserved_restore_validates_the_destination(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let mut definition = crate::test_support::network_segment::admin_segment(
            "preserved-destination",
            "192.0.2.0/29",
            "192.0.2.1",
            3,
        );
        definition.allocation_strategy = model::network_segment::AllocationStrategy::Reserved;
        let segment = crate::network_segment::persist(
            definition,
            &mut txn,
            model::network_segment::NetworkSegmentControllerState::Ready,
        )
        .await?;
        let mac: MacAddress = "02:00:00:00:48:03".parse()?;
        // .2 is outside the dynamic pool but is still a valid static host IP.
        DhcpReservation::Restore("192.0.2.2".parse()?).validate_segment(&segment, mac)?;
        let mut deleted = segment.clone();
        deleted.deleted = Some(chrono::Utc::now());
        let mut tenant = segment.clone();
        tenant.config.segment_type = NetworkSegmentType::Tenant;
        for (case, destination, address, diagnostic) in [
            ("deleted segment", &deleted, "192.0.2.2", "deleted segment"),
            ("tenant namespace", &tenant, "192.0.2.2", "Tenant segment"),
            (
                "removed prefix",
                &segment,
                "198.51.100.2",
                "does not belong",
            ),
            ("gateway", &segment, "192.0.2.1", "gateway or SVI"),
            (
                "network endpoint",
                &segment,
                "192.0.2.0",
                "network or broadcast",
            ),
            (
                "broadcast endpoint",
                &segment,
                "192.0.2.7",
                "network or broadcast",
            ),
        ] {
            let error = DhcpReservation::Restore(address.parse()?)
                .validate_segment(destination, mac)
                .unwrap_err();
            assert!(
                matches!(error, DatabaseError::FailedPrecondition(ref message) if message.contains(diagnostic)),
                "{case}: {error}"
            );
            assert!(error.to_string().contains(address), "{case}: {error}");
        }
        txn.rollback().await?;
        Ok(())
    }

    /// The allocator lock orders marking against SVI selection and segment
    /// deletion. HostInband's physical allocator must keep SVI ownership
    /// separate from an active physical MAC reservation.
    #[crate::sqlx_test]
    async fn preserved_learning_orders_svi_selection_and_rejects_an_existing_svi(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let mut definition = crate::test_support::network_segment::admin_segment(
            "preserved-svi-order",
            "192.0.2.0/29",
            "192.0.2.1",
            2,
        );
        definition.segment_type = NetworkSegmentType::HostInband;
        let segment = crate::network_segment::persist(
            definition,
            &mut txn,
            model::network_segment::NetworkSegmentControllerState::Ready,
        )
        .await?;
        txn.commit().await?;

        // These callers may hold other rows, so neither may block behind DHCP's
        // allocator lock. A failed attempt leaves the prefix and segment intact.
        let mut learning = pool.txn_begin().await?;
        crate::machine_interface::lock_network_segments_shared(&mut learning, &[segment.id])
            .await?;
        let mut contender = pool.txn_begin().await?;
        // A regression from try-locking to blocking must fail this test rather
        // than hang while the competing transaction is deliberately retained.
        sqlx::query("SET LOCAL lock_timeout = '2s'")
            .execute(contender.as_mut())
            .await?;
        for error in [
            crate::network_segment::allocate_svi_ip(&segment, &mut contender)
                .await
                .unwrap_err(),
            crate::network_segment::mark_as_deleted(&segment, &mut contender)
                .await
                .unwrap_err(),
        ] {
            assert!(
                matches!(error, DatabaseError::FailedPrecondition(ref message) if message.contains("retry")),
                "{error}"
            );
        }
        contender.rollback().await?;

        let mac: MacAddress = "02:00:00:00:48:01".parse()?;
        let interface = crate::machine_interface::create_without_addresses(
            &mut learning,
            &segment,
            &mac,
            true,
            model::machine_interface::InterfaceType::Data,
            None,
        )
        .await?;
        let expected = ExpectedInterface {
            mac_address: Some(mac),
            ip_allocation: Some(ExpectedInterfaceIpAllocation::Preserved),
            ..Default::default()
        };
        crate::machine_interface::initialize_dhcp_address_for_family(
            &mut learning,
            &interface,
            &segment,
            IpAddressFamily::Ipv4,
            Some(&expected),
        )
        .await?;
        learning.commit().await?;
        let learned = machine_interface_address::find_for_interface(&pool, interface.id).await?;
        assert_eq!(learned[0].address, "192.0.2.2".parse::<IpAddr>()?);
        assert_eq!(learned[0].reserved_by_mac, Some(mac));

        let mut txn = pool.txn_begin().await?;
        let svi = crate::network_segment::allocate_svi_ip(&segment, &mut txn).await?;
        assert_eq!(svi, "192.0.2.3".parse::<IpAddr>()?);
        txn.commit().await?;
        let current = crate::network_segment::find_by_name(&pool, "preserved-svi-order").await?;
        assert!(!current.is_marked_as_deleted());
        assert_eq!(current.prefixes[0].svi_ip, Some(svi));

        // An older reservation can predate SVI protection. It must stay parked
        // with a diagnostic rather than restoring onto the already selected SVI.
        let old_mac: MacAddress = "02:00:00:00:48:02".parse()?;
        let mut txn = pool.txn_begin().await?;
        machine_interface_address::insert_reserved(&mut txn, old_mac, svi, AllocationType::Static)
            .await?;
        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        crate::machine_interface::lock_network_segments_shared(&mut txn, &[segment.id]).await?;
        let old = crate::machine_interface::create_without_addresses(
            &mut txn,
            &current,
            &old_mac,
            true,
            model::machine_interface::InterfaceType::Data,
            None,
        )
        .await?;
        let error = crate::machine_interface::initialize_dhcp_address_for_family(
            &mut txn,
            &old,
            &current,
            IpAddressFamily::Ipv4,
            Some(&ExpectedInterface {
                mac_address: Some(old_mac),
                ..expected
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, DatabaseError::FailedPrecondition(ref message) if message.contains("SVI")),
            "{error}"
        );
        txn.rollback().await?;
        assert_eq!(
            machine_interface_address::find_reserved(&pool, Some(old_mac), None).await?[0].address,
            svi
        );
        assert_eq!(
            crate::network_segment::find_by_name(&pool, "preserved-svi-order")
                .await?
                .prefixes[0]
                .svi_ip,
            Some(svi)
        );
        Ok(())
    }
}
