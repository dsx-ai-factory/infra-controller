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
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use ::rpc::forge as rpc;
use lazy_static::lazy_static;
use mac_address::MacAddress;
use model::expected_machine::{
    BmcIpAllocationType, DpuLoopbackReservation, ExpectedInterface, ExpectedInterfaceIpAllocation,
    ExpectedInterfaceRole, ExpectedMachine, ExpectedMachineData, ExpectedMachineRequest,
    HostDpuPolicy, LegacyHostBmcOverrides,
};
use model::resource_pool::ResourcePoolEntryState;
use model::resource_pool::common::CommonPools;
use regex::Regex;
use uuid::Uuid;

use crate::CarbideError;
use crate::api::{Api, log_request_data, log_request_data_redacted};
use crate::handlers::expected_component_patch::{
    ExpectedComponent, UpdateField, UpdateMask, parse_bmc_ip, required_id, required_value,
    validate_bmc_mac, validate_single_interface_address,
};
use crate::handlers::interface_preallocator::{InterfacePreallocator, fixed_address_declarations};
use crate::handlers::static_address_metrics::PreallocationSuccess;

lazy_static! {
    // Keep the maximum at 32 to match `expected_machines.serial_number`.
    static ref CHASSIS_SERIAL_REGEX: Regex = Regex::new(r"^[A-Za-z0-9_-]{4,32}$").unwrap();
}

/// Returns one expected machine by database id or BMC MAC (from `ExpectedMachineRequest`).
pub(crate) async fn get(
    api: &Api,
    request: tonic::Request<rpc::ExpectedMachineRequest>,
) -> Result<tonic::Response<rpc::ExpectedMachine>, tonic::Status> {
    log_request_data(&request);

    let req: ExpectedMachineRequest = request
        .into_inner()
        .try_into()
        .map_err(|e| CarbideError::InvalidArgument(format!("{}", e)))?;

    let expected_machine = db::expected_machine::find(&api.database_connection, &req)
        .await
        .map_err(CarbideError::from)?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "expected_machine",
            id: req
                .id
                .map(|id| id.to_string())
                .or_else(|| req.bmc_mac_address.map(|mac| mac.to_string()))
                .unwrap_or_default(),
        })?;

    let response = rpc::ExpectedMachine::from(expected_machine);
    Ok(tonic::Response::new(response))
}

/// Adds an expected machine.
pub(crate) async fn add(
    api: &Api,
    request: tonic::Request<rpc::ExpectedMachine>,
) -> Result<tonic::Response<()>, tonic::Status> {
    log_request_data(&request);

    let machine = parse_expected_machine_for_insert(request.into_inner(), None)?;

    let mut txn = api.txn_begin().await?;
    ExpectedMachineWrite::for_create(&mut txn, &api.common_pools, machine)
        .await?
        .create(&mut txn)
        .await?;

    txn.commit().await?;

    Ok(tonic::Response::new(()))
}

/// `parse_expected_machine_for_insert` converts an RPC request into a
/// normalized `ExpectedMachine`. Callers use [`ExpectedMachineWrite`] to
/// validate and create the machine in one transaction.
///
/// Keeping parsing separate from [`add`] lets [`replace_all`] prepare
/// every replacement before it clears the current inventory.
fn parse_expected_machine_for_insert(
    mut request: rpc::ExpectedMachine,
    previous: Option<&ExpectedMachine>,
) -> Result<ExpectedMachine, CarbideError> {
    if carbide_utils::has_duplicates(&request.fallback_dpu_serial_numbers) {
        return Err(CarbideError::InvalidArgument(
            "duplicate dpu serial number found".to_string(),
        ));
    }

    if !CHASSIS_SERIAL_REGEX.is_match(&request.chassis_serial_number) {
        return Err(CarbideError::InvalidArgument(format!(
            "chassis serial is not formatted properly {}",
            request.chassis_serial_number
        )));
    }

    let parsed_mac: MacAddress = request
        .bmc_mac_address
        .parse::<MacAddress>()
        .map_err(CarbideError::from)?;

    let id = request
        .id
        .as_ref()
        .map(|u| {
            Uuid::parse_str(&u.value).map_err(|_| {
                CarbideError::InvalidArgument("invalid expected_machine id".to_string())
            })
        })
        .transpose()?;
    let mut overrides = merge_omitted_interface_fields(&mut request, previous)?;
    let db_data: ExpectedMachineData = request.try_into()?;
    let has_host_bmc =
        |data: &ExpectedMachineData| data.interfaces.iter().any(|i| i.role.is_host_bmc());
    if let Some(previous) = previous
        && !has_host_bmc(&db_data)
        && (overrides.replace_interfaces || !has_host_bmc(&previous.data))
    {
        // Replace-all resets omitted compatibility fields. The exception is
        // an unchanged Host at the BMC MAC: REST cannot also carry
        // its Preserved BMC policy in the interface list.
        let default_policy = if overrides.ip_address.is_none()
            && previous.data.bmc_ip_allocation == BmcIpAllocationType::Preserved
            && db_data.declares_host_mac(parsed_mac)
        {
            BmcIpAllocationType::Preserved
        } else {
            BmcIpAllocationType::Auto
        };
        overrides.ip_address.get_or_insert(None);
        overrides.ip_allocation.get_or_insert(default_policy);
    }

    let mut machine = ExpectedMachine {
        id,
        bmc_mac_address: parsed_mac,
        data: db_data,
    };

    normalize_host_bmc_configuration(&mut machine, previous, overrides)?;
    Ok(machine)
}

/// `validate_expected_machine_for_insert` applies the validation shared by the
/// `add` handler and the `expected_machines.json` import flow.
fn validate_expected_machine_for_insert(machine: &ExpectedMachine) -> Result<(), CarbideError> {
    validate_expected_interfaces(&machine.data.interfaces)?;
    validate_host_bmc_declaration(machine)?;
    validate_dpu_loopback_reservation_shape(machine)?;
    machine
        .data
        .bmc_ip_allocation
        .validate(machine.data.bmc_ip_address.is_some())
        .map_err(|msg| CarbideError::InvalidArgument(msg.to_string()))?;
    validate_fixed_addresses(&machine.data)?;
    validate_retain_hbn_config_on_boot_designation(machine)?;

    Ok(())
}

/// Validate retain-hbn-config-on-boot configuration rules.
///
/// The host BMC, DPU BMC, and DPU OS need non-expiring addresses so the
/// machine can power on while NICo's DHCP service is offline.
///
/// The Host BMC is judged through `effective_host_bmc`, because
/// `normalize_host_bmc` deliberately leaves a legacy-only declaration in the
/// compatibility columns instead of `interfaces`.
fn validate_retain_hbn_config_on_boot_designation(
    machine: &ExpectedMachine,
) -> Result<(), CarbideError> {
    if machine
        .data
        .host_lifecycle_profile
        .retain_hbn_config_on_boot
        != Some(true)
    {
        return Ok(());
    }

    let host_bmc = machine.effective_host_bmc();
    if host_bmc.resolved_ip_allocation() == ExpectedInterfaceIpAllocation::Dynamic {
        return Err(CarbideError::InvalidArgument(format!(
            "host bmc {}: a control-plane machine requires a fixed, retained, or preserved \
             ip_allocation on every {} interface, not dynamic",
            host_bmc.identity(),
            host_bmc.role,
        )));
    }

    // An undeclared DPU interface never reaches the allocation check below, and
    // takes a dynamic lease when its MAC first appears through DHCP. Require the
    // declaration unless the machine itself specifies Ignore; a site-wide
    // Ignore setting does not exempt the machine from this inventory check.
    if machine.data.dpu_policy != HostDpuPolicy::Ignore {
        for required in [ExpectedInterfaceRole::DpuBmc, ExpectedInterfaceRole::DpuOs] {
            if !machine
                .data
                .interfaces
                .iter()
                .any(|interface| interface.role == required)
            {
                return Err(CarbideError::InvalidArgument(format!(
                    "a control-plane machine must declare a {required} interface with a fixed, \
                     retained, or preserved ip_allocation, because an undeclared one uses dynamic"
                )));
            }
        }
    }

    for interface in &machine.data.interfaces {
        if !matches!(
            interface.role,
            ExpectedInterfaceRole::DpuBmc | ExpectedInterfaceRole::DpuOs
        ) {
            continue;
        }
        if interface.resolved_ip_allocation() == ExpectedInterfaceIpAllocation::Dynamic {
            return Err(CarbideError::InvalidArgument(format!(
                "interfaces entry {}: a control-plane machine requires a fixed, retained, or preserved \
                 ip_allocation on every {} interface, not dynamic",
                interface.identity(),
                interface.role,
            )));
        }
    }
    Ok(())
}

fn validate_fixed_addresses(data: &ExpectedMachineData) -> Result<(), CarbideError> {
    validate_single_interface_address("bmc_ip_address", data.bmc_ip_address)?;
    for interface in &data.interfaces {
        validate_single_interface_address(
            format_args!("interfaces entry {}: fixed_ip", interface.identity()),
            interface.fixed_ip,
        )?;
    }
    Ok(())
}

/// A DPU can claim a declared address just before an operator removes its
/// declaration. Another host can then pass address uniqueness even though the
/// first DPU still owns the address. Check the pool before commit so neither
/// the machine changes nor its new declarations become visible on rejection.
struct ExpectedMachineWrite<'a> {
    common_pools: &'a CommonPools,
    machine: ExpectedMachine,
    changed_loopbacks: Vec<(MacAddress, IpAddr)>,
}

impl<'a> ExpectedMachineWrite<'a> {
    /// Check changed addresses before any fixed-interface or inventory write.
    async fn prepare(
        txn: &mut sqlx::PgConnection,
        common_pools: &'a CommonPools,
        machine: ExpectedMachine,
        patch_fields: Option<&UpdateMask>,
    ) -> Result<Self, CarbideError> {
        validate_expected_machine_for_insert(&machine)?;
        // Full inventory writes revalidate the declarations they submit. A
        // sparse PATCH of unrelated fields need not revalidate the topology.
        if patch_fields.is_none_or(|fields| {
            fields.contains(UpdateField::HostNics)
                || (fields.contains(UpdateField::BmcIpAllocation)
                    && machine.data.bmc_ip_allocation == BmcIpAllocationType::Preserved)
        }) {
            validate_preserved_host_links(txn, &machine).await?;
        }
        let changed_loopbacks = changed_loopbacks_for_update(txn, &machine).await?;
        validate_loopback_ownership(txn, common_pools, &changed_loopbacks).await?;
        Ok(Self {
            common_pools,
            machine,
            changed_loopbacks,
        })
    }

    /// RPC creation does not otherwise reconcile fixed addresses. Startup import
    /// uses `prepare` directly because it runs before configured segments exist.
    async fn for_create(
        txn: &mut sqlx::PgConnection,
        common_pools: &'a CommonPools,
        machine: ExpectedMachine,
    ) -> Result<Self, CarbideError> {
        let write = Self::prepare(txn, common_pools, machine, None).await?;
        validate_fixed_address_segments(txn, &write.machine).await?;
        Ok(write)
    }

    /// Insert the machine, then recheck addresses whose declaration write may have waited.
    async fn create(self, txn: &mut sqlx::PgConnection) -> Result<(), CarbideError> {
        db::expected_machine::create(txn, self.machine).await?;
        validate_loopback_ownership(txn, self.common_pools, &self.changed_loopbacks).await
    }

    /// Reconcile physical interfaces before writing the new declarations. Both
    /// changes roll back if another DPU owns an address after the uniqueness check.
    async fn update(
        self,
        txn: &mut sqlx::PgConnection,
        preallocator: &InterfacePreallocator<'_>,
    ) -> Result<Vec<PreallocationSuccess>, CarbideError> {
        // An earlier item in an atomic batch can still hold the interface lock.
        // Do not hold a new loopback reservation while waiting for that interface.
        let preallocations = preallocator
            .update_machine_interfaces(txn, &self.machine)
            .await?;
        db::expected_machine::update(txn, &self.machine).await?;
        validate_loopback_ownership(txn, self.common_pools, &self.changed_loopbacks).await?;
        Ok(preallocations)
    }
}

/// Reject a fixed address that fixed-address reconciliation would reject
/// because no managed prefix contains it, or because it falls in a segment
/// of the wrong type. Update and Site Explorer apply this check when they
/// reconcile the address. Without it on create, a stored record could never
/// be updated.
async fn validate_fixed_address_segments(
    txn: &mut sqlx::PgConnection,
    machine: &ExpectedMachine,
) -> Result<(), CarbideError> {
    for interface in fixed_address_declarations(machine) {
        if interface.allows_static_assignments_fallback() {
            continue;
        }
        let Some(fixed_ip) = interface.fixed_ip else {
            continue;
        };
        db::network_segment::for_managed_static_address(
            &mut *txn,
            fixed_ip,
            interface.segment_type_guard(),
        )
        .await?;
    }
    Ok(())
}

/// The address of a DPU-served host admin link can move to another MAC on
/// failover. Reject Preserved as soon as inventory already identifies the link;
/// discovery and DHCP enforce the same restriction when topology arrives later.
async fn validate_preserved_host_links(
    txn: &mut sqlx::PgConnection,
    machine: &ExpectedMachine,
) -> Result<(), CarbideError> {
    // Test the actual link, not the role an operator gave its MAC. The
    // compatibility columns carry the effective policy for the BMC itself.
    let macs = machine
        .data
        .interfaces
        .iter()
        .filter(|interface| {
            !interface.role.is_dpu_loopback()
                && interface.mac_address != Some(machine.bmc_mac_address)
                && interface.ip_allocation == Some(ExpectedInterfaceIpAllocation::Preserved)
        })
        .filter_map(|interface| interface.mac_address)
        .chain(
            (machine.data.bmc_ip_allocation == BmcIpAllocationType::Preserved)
                .then_some(machine.bmc_mac_address),
        )
        .collect::<Vec<_>>();
    if let Some(mac) = db::machine_interface::find_dpu_served_host_admin_macs(&mut *txn, &macs)
        .await?
        .first()
    {
        return Err(CarbideError::InvalidArgument(format!(
            "cannot preserve an address on DPU-served host admin interface {mac}"
        )));
    }
    Ok(())
}

/// Reject duplicate per-family addresses in the request. The child table also
/// enforces uniqueness across machines and concurrent writers.
fn validate_dpu_loopback_reservation_shape(machine: &ExpectedMachine) -> Result<(), CarbideError> {
    let reservations = machine
        .data
        .dpu_loopback_reservations()
        .map_err(|message| CarbideError::InvalidArgument(message.to_string()))?;
    let mut addresses = HashSet::new();
    for interface in reservations
        .iter()
        .flat_map(DpuLoopbackReservation::interfaces)
    {
        if !addresses.insert(interface.fixed_ip) {
            return Err(CarbideError::InvalidArgument(
                "duplicate DPU loopback address in request".to_string(),
            ));
        }
    }
    Ok(())
}

/// Lock the host's existing declarations before any admin-interface writes, in
/// the same order as DPU creation. Compare IPv4 and IPv6 independently: adding
/// one family must not revalidate the other, even if replace-all recreates both.
async fn changed_loopbacks_for_update(
    txn: &mut sqlx::PgConnection,
    machine: &ExpectedMachine,
) -> Result<Vec<(MacAddress, IpAddr)>, CarbideError> {
    if !machine.data.replaces_dpu_loopbacks() {
        return Ok(Vec::new());
    }
    let incoming = machine
        .data
        .dpu_loopback_reservations()
        .map_err(|message| CarbideError::InvalidArgument(message.to_string()))?;
    db::expected_dpu_loopback_reservation::lock_for_machine(txn, machine.bmc_mac_address).await?;
    let existing =
        db::expected_dpu_loopback_reservation::find_for_machine(&mut *txn, machine.bmc_mac_address)
            .await?;
    let mut changed = Vec::new();
    for reservation in incoming {
        let stored = existing
            .iter()
            .find(|r| r.dpu_oob_net0_mac_address == reservation.dpu_oob_net0_mac_address);
        if let Some(ipv4) = reservation.loopback_ipv4
            && stored.and_then(|r| r.loopback_ipv4) != Some(ipv4)
        {
            changed.push((reservation.dpu_oob_net0_mac_address, IpAddr::V4(ipv4)));
        }
        if let Some(ipv6) = reservation.loopback_ipv6
            && stored.and_then(|r| r.loopback_ipv6) != Some(ipv6)
        {
            changed.push((reservation.dpu_oob_net0_mac_address, IpAddr::V6(ipv6)));
        }
    }
    Ok(changed)
}

/// Check each changed address before writing and again after declaration uniqueness.
/// Under READ COMMITTED the second read sees claims committed while the write waited.
async fn validate_loopback_ownership(
    txn: &mut sqlx::PgConnection,
    common_pools: &CommonPools,
    changed: &[(MacAddress, IpAddr)],
) -> Result<(), CarbideError> {
    for &(dpu_mac, ip) in changed {
        let owner = match reservable_loopback_state(txn, common_pools, ip).await? {
            ResourcePoolEntryState::Free => continue,
            ResourcePoolEntryState::Allocated { owner, .. } => owner,
        };
        if !pool_owner_is_dpu_oob_net0_mac(txn, &owner, dpu_mac).await? {
            return Err(CarbideError::FailedPrecondition(format!(
                "cannot verify that the DPU with OS/admin MAC {dpu_mac} owns allocated loopback address {ip}"
            )));
        }
    }
    Ok(())
}

/// Read an explicitly requestable pool value without claiming it or locking the row.
async fn reservable_loopback_state(
    txn: &mut sqlx::PgConnection,
    common_pools: &CommonPools,
    value: IpAddr,
) -> Result<ResourcePoolEntryState, CarbideError> {
    let (pool_label, info) = match value {
        IpAddr::V4(_) => {
            let pool = &common_pools.ethernet.pool_loopback_ip;
            (
                pool.name(),
                db::resource_pool::find_value_in_pool(pool, &mut *txn, &value).await?,
            )
        }
        IpAddr::V6(ipv6) => {
            let pool = &common_pools.ethernet.pool_loopback_ip_v6;
            (
                pool.name(),
                db::resource_pool::find_value_in_pool(pool, &mut *txn, &ipv6).await?,
            )
        }
    };
    let Some(info) = info else {
        return Err(CarbideError::InvalidArgument(format!(
            "loopback address {value} is not a member of the {pool_label} pool"
        )));
    };
    if info.auto_assign {
        return Err(CarbideError::InvalidArgument(format!(
            "loopback address {value} is auto-assignable in the {pool_label} pool; \
             reserve it from a non-auto-assign range"
        )));
    }
    Ok(info.state)
}

/// Accept an address already held by the DPU with this OS/admin MAC.
async fn pool_owner_is_dpu_oob_net0_mac(
    txn: &mut sqlx::PgConnection,
    owner: &str,
    intended_dpu_oob_net0_mac: MacAddress,
) -> Result<bool, CarbideError> {
    let Ok(owner_id) = owner.parse::<carbide_uuid::machine::DpuMachineId>() else {
        tracing::warn!(
            pool_owner = owner,
            dpu_oob_net0_mac_address = %intended_dpu_oob_net0_mac,
            "Loopback pool owner is not a valid DPU machine ID"
        );
        return Ok(false);
    };
    Ok(db::machine_interface::dpu_owns_oob_mac(txn, &owner_id, intended_dpu_oob_net0_mac).await?)
}

/// Replace-all recreates parent rows. Preserve loopbacks that an older client
/// cannot represent before the delete cascades through the child table.
fn preserve_omitted_dpu_loopback_reservations(
    replacement: &mut rpc::ExpectedMachine,
    existing: Option<&ExpectedMachine>,
) {
    if replacement.replace_dpu_loopbacks
        || replacement
            .interfaces()
            .iter()
            .any(|i| i.role == Some(rpc::ExpectedInterfaceRole::DpuLoopback as i32))
    {
        return;
    }
    if let Some(existing) = existing {
        replacement.interfaces_mut().extend(
            existing
                .data
                .interfaces
                .iter()
                .filter(|i| i.role.is_dpu_loopback())
                .cloned()
                .map(rpc::ExpectedInterface::from),
        );
    }
}

/// Create missing expected_machines that aren't already in the database,
/// checking shape and live loopback pool membership for each new entry. This is
/// currently purely used by the expected_machines.json import path only, but
/// lives here so it shares the same validation codepath as the API handler --
/// including rejecting a DPU loopback reservation whose address is outside its
/// pool, auto-assignable, or allocated without proof of ownership by the intended DPU.
///
/// Unlike the RPC create paths, it does not reject a fixed address outside
/// every managed prefix. Startup runs this import before it creates the
/// configured network segments, so the segment for a valid address may not
/// exist yet, and failing here would stop nico-api from starting before it
/// could create that segment. Such a record is rejected on its first update.
pub(crate) async fn create_missing_from(
    txn: &mut sqlx::PgConnection,
    common_pools: &CommonPools,
    expected_machines: &[ExpectedMachine],
) -> Result<(), CarbideError> {
    let existing_macs: HashSet<MacAddress> = db::expected_machine::find_all(&mut *txn)
        .await?
        .into_iter()
        .map(|m| m.bmc_mac_address)
        .collect();

    for expected_machine in expected_machines {
        if existing_macs.contains(&expected_machine.bmc_mac_address) {
            tracing::debug!(
                bmc_mac_address = %expected_machine.bmc_mac_address,
                "Expected machine already exists; not overwriting",
            );
            continue;
        }
        let mut expected_machine = expected_machine.clone();
        // Legacy-only bootstrap entries use the compatibility policy's inferred
        // address. Preserve that behavior for files written before Preserved.
        let overrides = if expected_machine.data.bmc_ip_allocation == BmcIpAllocationType::Preserved
            || expected_machine
                .data
                .interfaces
                .iter()
                .any(|interface| interface.role.is_host_bmc())
        {
            LegacyHostBmcOverrides {
                ip_address: expected_machine.data.bmc_ip_address.map(Some),
                ip_allocation: (expected_machine.data.bmc_ip_allocation
                    != BmcIpAllocationType::Auto)
                    .then_some(expected_machine.data.bmc_ip_allocation),
                ..Default::default()
            }
        } else {
            LegacyHostBmcOverrides::default()
        };
        normalize_host_bmc_configuration(&mut expected_machine, None, overrides)?;
        ExpectedMachineWrite::prepare(txn, common_pools, expected_machine, None)
            .await?
            .create(txn)
            .await?;
    }

    Ok(())
}

/// Deletes an expected machine by id or BMC MAC.
pub(crate) async fn delete(
    api: &Api,
    request: tonic::Request<rpc::ExpectedMachineRequest>,
) -> Result<tonic::Response<()>, tonic::Status> {
    log_request_data(&request);

    let req: ExpectedMachineRequest = request
        .into_inner()
        .try_into()
        .map_err(|e| CarbideError::InvalidArgument(format!("{}", e)))?;

    let mut txn = api.txn_begin().await?;

    db::expected_machine::delete(&mut txn, &req)
        .await
        .map_err(CarbideError::from)?;

    txn.commit().await?;

    Ok(tonic::Response::new(()))
}

/// Updates an expected machine row and reconciles configured fixed BMC and
/// nested-interface addresses. Existing addressed interfaces remain unchanged;
/// operators use `machine-interfaces assign-address` to update those rows.
pub(crate) async fn update(
    api: &Api,
    request: tonic::Request<rpc::ExpectedMachine>,
) -> Result<tonic::Response<()>, tonic::Status> {
    let preallocator = InterfacePreallocator::new(
        &api.instrumentation,
        api.runtime_config.retained_boot_interface_window,
    );
    log_request_data(&request);

    let mut request = request.into_inner();
    if carbide_utils::has_duplicates(&request.fallback_dpu_serial_numbers) {
        return Err(
            CarbideError::InvalidArgument("duplicate dpu serial number found".to_string()).into(),
        );
    }
    // Save fields needed later before moving `request` into data conversion
    let id = request
        .id
        .as_ref()
        .map(|u| {
            Uuid::parse_str(&u.value).map_err(|_| {
                CarbideError::InvalidArgument("invalid expected_machine id".to_string())
            })
        })
        .transpose()?;
    let parsed_mac: MacAddress = request
        .bmc_mac_address
        .parse::<MacAddress>()
        .map_err(CarbideError::from)?;
    let mut txn = api.txn_begin().await?;
    let existing = db::expected_machine::find_for_update(
        &mut txn,
        &ExpectedMachineRequest {
            id,
            bmc_mac_address: Some(parsed_mac),
        },
    )
    .await?;
    ensure_bmc_mac_unchanged(existing.as_ref(), parsed_mac)?;
    let overrides = merge_omitted_interface_fields(&mut request, existing.as_ref())?;
    let data: ExpectedMachineData = request.try_into()?;

    let mut machine = ExpectedMachine {
        id,
        bmc_mac_address: parsed_mac,
        data,
    };
    normalize_host_bmc_configuration(&mut machine, existing.as_ref(), overrides)?;
    let preallocations = ExpectedMachineWrite::prepare(&mut txn, &api.common_pools, machine, None)
        .await?
        .update(&mut txn, &preallocator)
        .await?;

    txn.commit().await?;

    preallocator.record_committed(preallocations);

    Ok(tonic::Response::new(()))
}

struct ExpectedMachinePatch {
    expected_machine_id: Uuid,
    fields: UpdateMask,
    patch: rpc::ExpectedMachine,
    bmc_overrides: LegacyHostBmcOverrides,
    dpu_policy: Option<HostDpuPolicy>,
}

impl TryFrom<rpc::PatchExpectedMachineRequest> for ExpectedMachinePatch {
    type Error = CarbideError;

    fn try_from(request: rpc::PatchExpectedMachineRequest) -> Result<Self, Self::Error> {
        let fields = UpdateMask::parse(
            request.update_mask.map(|mask| mask.paths),
            ExpectedComponent::Machine,
        )?;
        let mut patch = request.expected_machine.ok_or_else(|| {
            CarbideError::InvalidArgument("expected_machine is required".to_string())
        })?;
        let expected_machine_id = required_id(patch.id.take(), "id")?;
        fields.validate_bmc_credentials(&patch.bmc_username, &patch.bmc_password)?;
        if fields.contains(UpdateField::ChassisSerialNumber)
            && !CHASSIS_SERIAL_REGEX.is_match(&patch.chassis_serial_number)
        {
            return Err(CarbideError::InvalidArgument(
                "chassis serial must contain 4-32 ASCII letters, digits, hyphens, or underscores"
                    .to_string(),
            ));
        }
        if fields.contains(UpdateField::FallbackDpuSerialNumbers)
            && carbide_utils::has_duplicates(&patch.fallback_dpu_serial_numbers)
        {
            return Err(CarbideError::InvalidArgument(
                "duplicate dpu serial number found".to_string(),
            ));
        }
        for (field, value, path) in [
            (
                UpdateField::IsDpfEnabled,
                patch.is_dpf_enabled,
                "is_dpf_enabled",
            ),
            (
                UpdateField::DisableLockdown,
                patch
                    .host_lifecycle_profile
                    .as_ref()
                    .and_then(|profile| profile.disable_lockdown),
                "host_lifecycle_profile.disable_lockdown",
            ),
            (
                UpdateField::RetainHBNConfigOnBoot,
                patch
                    .host_lifecycle_profile
                    .as_ref()
                    .and_then(|profile| profile.retain_hbn_config_on_boot),
                "host_lifecycle_profile.retain_hbn_config_on_boot",
            ),
            (
                UpdateField::DefaultPauseIngestionAndPoweron,
                patch.default_pause_ingestion_and_poweron,
                "default_pause_ingestion_and_poweron",
            ),
            (
                UpdateField::BmcRetainCredentials,
                patch.bmc_retain_credentials,
                "bmc_retain_credentials",
            ),
        ] {
            if fields.contains(field) {
                required_value(value, path)?;
            }
        }
        let bmc_ip_address = if fields.contains(UpdateField::BmcIpAddress) {
            let address = required_value(patch.bmc_ip_address.as_deref(), "bmc_ip_address")?;
            Some(parse_bmc_ip(address)?)
        } else {
            None
        };
        let bmc_ip_allocation = if fields.contains(UpdateField::BmcIpAllocation) {
            let value = required_value(patch.bmc_ip_allocation, "bmc_ip_allocation")?;
            Some(BmcIpAllocationType::from(
                rpc::BmcIpAllocationType::try_from(value).map_err(|_| {
                    CarbideError::InvalidArgument(format!("invalid bmc_ip_allocation: {value}"))
                })?,
            ))
        } else {
            None
        };
        let dpu_policy = if fields.contains(UpdateField::DpuMode) {
            let value = required_value(patch.dpu_mode, "dpu_mode")?;
            Some(HostDpuPolicy::from(rpc::DpuMode::try_from(value).map_err(
                |_| CarbideError::InvalidArgument(format!("invalid dpu_mode: {value}")),
            )?))
        } else {
            None
        };
        let bmc_overrides = LegacyHostBmcOverrides {
            ip_address: bmc_ip_address,
            ip_allocation: bmc_ip_allocation,
            replace_interfaces: fields.contains(UpdateField::HostNics),
            ..Default::default()
        };
        Ok(Self {
            expected_machine_id,
            fields,
            patch,
            bmc_overrides,
            dpu_policy,
        })
    }
}

pub(crate) async fn patch_expected_machine(
    api: &Api,
    request: tonic::Request<rpc::PatchExpectedMachineRequest>,
) -> Result<tonic::Response<()>, tonic::Status> {
    let patch = ExpectedMachinePatch::try_from(request.into_inner())?;
    apply_machine_patches(api, vec![patch]).await?;
    Ok(tonic::Response::new(()))
}

pub(crate) async fn patch_expected_machines(
    api: &Api,
    request: tonic::Request<rpc::PatchExpectedMachinesRequest>,
) -> Result<tonic::Response<()>, tonic::Status> {
    let request = request.into_inner();
    if request.patches.is_empty() {
        return Err(CarbideError::InvalidArgument("patches must not be empty".to_string()).into());
    }
    let patches = request
        .patches
        .into_iter()
        .map(ExpectedMachinePatch::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    apply_machine_patches(api, patches).await?;
    Ok(tonic::Response::new(()))
}

async fn apply_machine_patches(
    api: &Api,
    mut patches: Vec<ExpectedMachinePatch>,
) -> Result<(), CarbideError> {
    let preallocator = InterfacePreallocator::new(
        &api.instrumentation,
        api.runtime_config.retained_boot_interface_window,
    );
    log_request_data_redacted(match patches.as_slice() {
        [patch] => format!("expected_machine_id: {}", patch.expected_machine_id),
        _ => format!("expected-machine patches: {}", patches.len()),
    });
    // Match the legacy batch lock order so overlapping writers cannot wait
    // for the same rows in opposite directions.
    patches.sort_by_key(|patch| patch.expected_machine_id);
    if patches
        .windows(2)
        .any(|pair| pair[0].expected_machine_id == pair[1].expected_machine_id)
    {
        return Err(CarbideError::InvalidArgument(
            "duplicate expected machine id in patch batch".to_string(),
        ));
    }
    let mut txn = api.txn_begin().await?;
    // Only a batch that replaces both machines' interface lists can move
    // a MAC between them. Keep DHCP's owner lookup outside that move.
    if patches
        .iter()
        .filter(|patch| patch.fields.contains(UpdateField::HostNics))
        .nth(1)
        .is_some()
    {
        db::expected_machine::lock_for_bulk_update(&mut txn).await?;
    }
    // Even a metadata edit reconciles stored Fixed addresses. Lock all target
    // rows in ID order before the first edit can acquire an allocator lock.
    let mut locked = Vec::with_capacity(patches.len());
    for patch in patches {
        let machine = db::expected_machine::find_for_update(
            &mut txn,
            &ExpectedMachineRequest {
                id: Some(patch.expected_machine_id),
                bmc_mac_address: None,
            },
        )
        .await?;
        locked.push((patch, machine));
    }
    let mut preallocations = Vec::new();
    for (patch, machine) in locked {
        // Report a missing target in patch order, after any earlier validation error.
        let machine = machine.ok_or_else(|| CarbideError::NotFoundError {
            kind: "expected_machine",
            id: patch.expected_machine_id.to_string(),
        })?;
        match apply_machine_patch(&mut txn, &api.common_pools, machine, patch, &preallocator).await
        {
            Ok(applied) => preallocations.extend(applied),
            Err(error) => {
                txn.rollback_or_log("expected-machine patch failure").await;
                return Err(error);
            }
        }
    }
    txn.commit().await?;
    preallocator.record_committed(preallocations);
    Ok(())
}

async fn apply_machine_patch(
    txn: &mut sqlx::PgConnection,
    common_pools: &CommonPools,
    mut machine: ExpectedMachine,
    request: ExpectedMachinePatch,
    preallocator: &InterfacePreallocator<'_>,
) -> Result<Vec<PreallocationSuccess>, CarbideError> {
    let ExpectedMachinePatch {
        fields,
        mut patch,
        mut bmc_overrides,
        dpu_policy,
        ..
    } = request;
    validate_bmc_mac(&patch.bmc_mac_address, machine.bmc_mac_address)?;
    if fields.is_empty() {
        return Ok(Vec::new());
    }
    if fields.contains(UpdateField::HostNics)
        || bmc_overrides.ip_address.is_some()
        || bmc_overrides.ip_allocation.is_some()
    {
        let previous = machine.clone();
        if fields.contains(UpdateField::HostNics) {
            bmc_overrides.inherited_host_bmc_policy =
                preserve_omitted_rpc_role_and_allocation(&mut patch, Some(&previous));
            preserve_omitted_dpu_loopback_reservations(&mut patch, Some(&previous));
            machine.data.replace_dpu_loopbacks = patch.replace_dpu_loopbacks;
            // Preserve the explicit reset before converting Unspecified to
            // the model's inferred allocation policy.
            if bmc_overrides.ip_allocation.is_none()
                && patch.interfaces().iter().any(|interface| {
                    interface.role == Some(rpc::ExpectedInterfaceRole::HostBmc as i32)
                        && interface.ip_allocation
                            == Some(rpc::ExpectedInterfaceIpAllocation::Unspecified as i32)
                })
            {
                bmc_overrides.ip_allocation = Some(BmcIpAllocationType::Auto);
            }
            machine.data.interfaces = std::mem::take(patch.interfaces_mut())
                .into_iter()
                .map(ExpectedInterface::try_from)
                .collect::<Result<Vec<_>, _>>()?;
        }
        validate_host_bmc_declaration(&machine)?;
        validate_bmc_identity_role(&machine, Some(&previous))?;
        machine
            .normalize_host_bmc_patch(&previous, bmc_overrides)
            .map_err(|message| CarbideError::InvalidArgument(format!("host BMC: {message}")))?;
    }
    if fields.contains(UpdateField::BmcUsername) {
        machine.data.bmc_username = patch.bmc_username;
    }
    if fields.contains(UpdateField::BmcPassword) {
        machine.data.bmc_password = patch.bmc_password;
    }
    if fields.contains(UpdateField::ChassisSerialNumber) {
        machine.data.serial_number = patch.chassis_serial_number;
    }
    if fields.contains(UpdateField::FallbackDpuSerialNumbers) {
        machine.data.fallback_dpu_serial_numbers = patch.fallback_dpu_serial_numbers;
    }
    if fields.contains(UpdateField::SkuId) {
        machine.data.sku_id = patch.sku_id;
    }
    if fields.contains(UpdateField::RackId) {
        machine.data.rack_id = patch.rack_id;
    }
    if fields.contains(UpdateField::IsDpfEnabled) {
        machine.data.dpf_enabled = patch.is_dpf_enabled;
    }
    if fields.contains(UpdateField::ServerName) {
        machine.data.server_name = patch.server_name;
    }
    if fields.contains(UpdateField::DefaultPauseIngestionAndPoweron) {
        machine.data.default_pause_ingestion_and_poweron =
            patch.default_pause_ingestion_and_poweron;
    }
    if fields.contains(UpdateField::BmcRetainCredentials) {
        machine.data.bmc_retain_credentials = patch.bmc_retain_credentials;
    }
    if let Some(dpu_policy) = dpu_policy {
        machine.data.dpu_policy = dpu_policy;
    }
    if fields.contains(UpdateField::DisableLockdown) {
        machine.data.host_lifecycle_profile.disable_lockdown = patch
            .host_lifecycle_profile
            .as_ref()
            .and_then(|profile| profile.disable_lockdown);
    }
    if fields.contains(UpdateField::RetainHBNConfigOnBoot) {
        machine
            .data
            .host_lifecycle_profile
            .retain_hbn_config_on_boot = patch
            .host_lifecycle_profile
            .and_then(|profile| profile.retain_hbn_config_on_boot);
    }
    fields.update_metadata(patch.metadata, &mut machine.data.metadata)?;
    // Match the replacement RPC's validation of the complete metadata.
    machine
        .data
        .metadata
        .validate(false)
        .map_err(|error| CarbideError::InvalidArgument(error.to_string()))?;
    ExpectedMachineWrite::prepare(txn, common_pools, machine, Some(&fields))
        .await?
        .update(txn, preallocator)
        .await
}

/// Replace the complete expected-machine inventory in one transaction.
///
/// Entries are prepared against the previous inventory. The clear, inserts,
/// and final live loopback checks commit together or leave that inventory intact.
pub(crate) async fn replace_all(
    api: &Api,
    request: tonic::Request<rpc::ExpectedMachineList>,
) -> Result<tonic::Response<()>, tonic::Status> {
    log_request_data(&request);
    let request = request.into_inner();

    let mut txn = api.txn_begin().await?;
    let previous = db::expected_machine::find_all_for_replace(&mut txn).await?;
    let replacements = request.expected_machines;

    let mut seen_bmc_macs = HashSet::with_capacity(replacements.len());
    let mut seen_ids = HashSet::with_capacity(replacements.len());
    let mut parsed_replacements = Vec::with_capacity(replacements.len());
    for replacement in replacements {
        let existing = find_previous_expected_machine(&previous, &replacement);
        let parsed = parse_expected_machine_for_insert(replacement, existing)?;
        let write = ExpectedMachineWrite::for_create(&mut txn, &api.common_pools, parsed).await?;
        if !seen_bmc_macs.insert(write.machine.bmc_mac_address) {
            return Err(CarbideError::InvalidArgument(format!(
                "duplicate expected machine BMC MAC address {} in replacement list",
                write.machine.bmc_mac_address,
            ))
            .into());
        }
        if let Some(id) = write.machine.id
            && !seen_ids.insert(id)
        {
            return Err(CarbideError::InvalidArgument(format!(
                "duplicate expected machine id {id} in replacement list",
            ))
            .into());
        }
        parsed_replacements.push(write);
    }

    db::expected_machine::clear(&mut txn).await?;
    for write in parsed_replacements {
        // Replace-all returns the database's insertion error directly, unlike Add.
        db::expected_machine::create(&mut txn, write.machine).await?;
        validate_loopback_ownership(&mut txn, write.common_pools, &write.changed_loopbacks).await?;
    }
    txn.commit().await?;

    Ok(tonic::Response::new(()))
}

/// Lists all expected machines (includes configured `bmc_ip_address` when set).
pub(crate) async fn get_all(
    api: &Api,
    request: tonic::Request<()>,
) -> Result<tonic::Response<rpc::ExpectedMachineList>, tonic::Status> {
    log_request_data(&request);

    let expected_machine_list: Vec<ExpectedMachine> =
        db::expected_machine::find_all(&api.database_connection).await?;

    Ok(tonic::Response::new(rpc::ExpectedMachineList {
        expected_machines: expected_machine_list.into_iter().map(Into::into).collect(),
    }))
}

/// Lists expected machines joined to explored interfaces / machines (linkage view).
pub(crate) async fn get_linked(
    api: &Api,
    request: tonic::Request<()>,
) -> Result<tonic::Response<rpc::LinkedExpectedMachineList>, tonic::Status> {
    log_request_data(&request);

    let out = db::expected_machine::find_all_linked(&api.database_connection).await?;
    let list = rpc::LinkedExpectedMachineList {
        expected_machines: out.into_iter().map(|m| m.into()).collect(),
    };
    Ok(tonic::Response::new(list))
}

/// Lists host BMC endpoints that Site Explorer has explored but whose MAC is
/// not listed in any of `expected_machines`, `expected_power_shelf`, or
/// `expected_switch`. DPUs, power shelves, and switches are filtered out so the
/// response only contains actual host BMCs.
///
/// An entry with a non-null `machine_id` is an orphan: the host was ingested
/// before its `expected_machines` row was removed.
pub(crate) async fn get_all_unexpected_machines(
    api: &Api,
    request: tonic::Request<()>,
) -> Result<tonic::Response<rpc::UnexpectedMachineList>, tonic::Status> {
    log_request_data(&request);

    let out = db::expected_machine::find_all_unexpected(&api.database_connection).await?;
    let list = rpc::UnexpectedMachineList {
        unexpected_machines: out.into_iter().map(Into::into).collect(),
    };
    Ok(tonic::Response::new(list))
}

/// Deletes every expected machine row.
pub(crate) async fn delete_all(
    api: &Api,
    request: tonic::Request<()>,
) -> Result<tonic::Response<()>, tonic::Status> {
    log_request_data(&request);

    let mut txn = api.txn_begin().await?;

    db::expected_machine::clear(&mut txn).await?;

    txn.commit().await?;

    Ok(tonic::Response::new(()))
}

/// Reject invalid expected-interface allocation and primary declarations.
fn validate_expected_interfaces(interfaces: &[ExpectedInterface]) -> Result<(), CarbideError> {
    validate_expected_interface_role_and_allocation(interfaces)?;
    validate_at_most_one_primary_interface(interfaces)
}

/// `validate_expected_interface_role_and_allocation` checks only the role and
/// allocation fields added to expected interfaces.
///
/// Batch update historically did not apply the older Expected Machine
/// validators, so it uses this narrower check to avoid changing legacy batch
/// behavior.
fn validate_expected_interface_role_and_allocation(
    interfaces: &[ExpectedInterface],
) -> Result<(), CarbideError> {
    let mut roles_by_mac: HashMap<MacAddress, Vec<model::expected_machine::ExpectedInterfaceRole>> =
        HashMap::new();
    for interface in interfaces {
        interface
            .validate_identity()
            .map_err(|message| CarbideError::InvalidArgument(message.to_string()))?;
        interface.validate_ip_allocation().map_err(|message| {
            CarbideError::InvalidArgument(format!(
                "interfaces entry {}: {message}",
                interface.identity(),
            ))
        })?;
        let host_bmc_compatibility_false =
            interface.role.is_host_bmc() && interface.primary == Some(false);
        if interface.primary.is_some() && !interface.role.is_host() && !host_bmc_compatibility_false
        {
            return Err(CarbideError::InvalidArgument(format!(
                "only a role=host interface may set primary; {} has role {}",
                interface.identity(),
                interface.role,
            )));
        }
        if let Some(mac) = interface.mac_address {
            let roles = roles_by_mac.entry(mac).or_default();
            for &role in roles.iter() {
                use model::expected_machine::ExpectedInterfaceRole::{DpuLoopback, DpuOs};
                if role != interface.role
                    && !matches!(
                        (role, interface.role),
                        (DpuOs, DpuLoopback) | (DpuLoopback, DpuOs)
                    )
                {
                    return Err(CarbideError::InvalidArgument(format!(
                        "interfaces entries for MAC {mac} must use the same role except DpuOs/DpuLoopback; found {role} and {}",
                        interface.role
                    )));
                }
            }
            roles.push(interface.role);
        }
    }

    Ok(())
}

/// Validate the Host BMC declaration before normalization can correct its
/// identity fields.
///
/// The top-level MAC remains the ExpectedMachine alternate key, so a nested
/// Host BMC must use that same address. An explicit `primary=false` remains
/// accepted for clients that serialize false for every interface; the
/// normalized declaration omits it.
fn validate_host_bmc_declaration(machine: &ExpectedMachine) -> Result<(), CarbideError> {
    let host_bmcs = machine
        .data
        .interfaces
        .iter()
        .filter(|interface| interface.role.is_host_bmc())
        .collect::<Vec<_>>();
    if host_bmcs.len() > 1 {
        return Err(CarbideError::InvalidArgument(format!(
            "at most one role=host_bmc interface may be configured, got {}",
            host_bmcs.len(),
        )));
    }

    if let Some(host_bmc) = host_bmcs.first() {
        if host_bmc
            .mac_address
            .is_some_and(|mac| mac != machine.bmc_mac_address)
        {
            return Err(CarbideError::InvalidArgument(format!(
                "role=host_bmc interface MAC {} must match expected machine BMC MAC {}",
                host_bmc.identity(),
                machine.bmc_mac_address,
            )));
        }
        if host_bmc.primary == Some(true) {
            return Err(CarbideError::InvalidArgument(format!(
                "role=host_bmc interface {} cannot set primary=true",
                host_bmc.identity(),
            )));
        }
    }

    Ok(())
}

/// Reject a new interface role that conflicts with the machine's BMC identity.
///
/// Existing rows may predate the HostBmc role, so an update may carry an
/// unchanged conflicting declaration forward. Runtime lookup still gives the
/// top-level BMC identity precedence for those rows.
fn validate_bmc_identity_role(
    machine: &ExpectedMachine,
    previous: Option<&ExpectedMachine>,
) -> Result<(), CarbideError> {
    let conflicts = machine
        .data
        .interfaces
        .iter()
        .filter(|interface| {
            interface.mac_address == Some(machine.bmc_mac_address) && !interface.role.is_host_bmc()
        })
        .collect::<Vec<_>>();
    if conflicts.is_empty() {
        return Ok(());
    }

    let unchanged_legacy_conflicts = previous.is_some_and(|previous| {
        let mut previous_conflicts = previous
            .data
            .interfaces
            .iter()
            .filter(|interface| {
                interface.mac_address == Some(previous.bmc_mac_address)
                    && !interface.role.is_host_bmc()
            })
            .collect::<Vec<_>>();
        conflicts.len() == previous_conflicts.len()
            && conflicts.iter().all(|interface| {
                previous_conflicts
                    .iter()
                    .position(|previous| *previous == *interface)
                    .map(|index| previous_conflicts.swap_remove(index))
                    .is_some()
            })
    });
    if unchanged_legacy_conflicts {
        return Ok(());
    }

    let interface = conflicts[0];
    Err(CarbideError::InvalidArgument(format!(
        "expected machine BMC MAC {} may only be configured with role=host_bmc, got role={}",
        machine.bmc_mac_address, interface.role,
    )))
}

/// Apply Host BMC compatibility fields and normalize a configured nested
/// declaration without adding one to legacy-only rows.
fn normalize_host_bmc_configuration(
    machine: &mut ExpectedMachine,
    previous: Option<&ExpectedMachine>,
    overrides: LegacyHostBmcOverrides,
) -> Result<(), CarbideError> {
    validate_host_bmc_declaration(machine)?;
    validate_bmc_identity_role(machine, previous)?;
    machine
        .normalize_host_bmc(previous, overrides)
        .map_err(|message| CarbideError::InvalidArgument(format!("host BMC: {message}")))
}

/// ExpectedMachine updates cannot change the BMC MAC stored as the alternate
/// key.
///
/// The database update selects by ID when one is present but intentionally
/// leaves `bmc_mac_address` unchanged. Reject a different submitted value
/// before it can be normalized into `interfaces`.
fn ensure_bmc_mac_unchanged(
    existing: Option<&ExpectedMachine>,
    submitted_bmc_mac_address: MacAddress,
) -> Result<(), CarbideError> {
    if let Some(existing) = existing
        && existing.bmc_mac_address != submitted_bmc_mac_address
    {
        return Err(CarbideError::InvalidArgument(format!(
            "expected machine update cannot change BMC MAC address from {} to {}",
            existing.bmc_mac_address, submitted_bmc_mac_address,
        )));
    }
    Ok(())
}

/// `validate_at_most_one_primary_interface` rejects competing machine-wide Host
/// primary declarations. DPU roles define their own primary behavior and may
/// not set this field.
fn validate_at_most_one_primary_interface(
    interfaces: &[ExpectedInterface],
) -> Result<(), CarbideError> {
    let primaries: Vec<_> = interfaces
        .iter()
        .filter(|n| n.primary == Some(true))
        .map(ExpectedInterface::identity)
        .collect();
    if primaries.len() > 1 {
        return Err(CarbideError::InvalidArgument(format!(
            "at most one role=host interface may be flagged primary=true, got {}: {}",
            primaries.len(),
            primaries.join(", ")
        )));
    }
    Ok(())
}

/// `find_previous_expected_machine` finds the stored row whose newly-added
/// interface fields may need to survive a replacement request.
///
/// Prefer the stable ID so a BMC MAC change still matches the same row. Older
/// clients may omit the ID, so the BMC MAC remains the compatibility fallback.
fn find_previous_expected_machine<'a>(
    previous: &'a [ExpectedMachine],
    replacement: &rpc::ExpectedMachine,
) -> Option<&'a ExpectedMachine> {
    replacement
        .id
        .as_ref()
        .and_then(|id| Uuid::parse_str(&id.value).ok())
        .and_then(|id| previous.iter().find(|machine| machine.id == Some(id)))
        .or_else(|| {
            replacement
                .bmc_mac_address
                .parse::<MacAddress>()
                .ok()
                .and_then(|mac_address| {
                    previous
                        .iter()
                        .find(|machine| machine.bmc_mac_address == mac_address)
                })
        })
}

fn merge_omitted_interface_fields(
    replacement: &mut rpc::ExpectedMachine,
    previous: Option<&ExpectedMachine>,
) -> Result<LegacyHostBmcOverrides, CarbideError> {
    let inherited_host_bmc_policy = preserve_omitted_rpc_role_and_allocation(replacement, previous);
    preserve_omitted_dpu_loopback_reservations(replacement, previous);
    Ok(LegacyHostBmcOverrides {
        inherited_host_bmc_policy,
        ..LegacyHostBmcOverrides::try_from(&*replacement)?
    })
}

/// Preserve omitted role and allocation fields unknown to older RPC clients.
/// Return whether the Host BMC allocation policy came from stored inventory.
///
/// `None` means the field was absent, while an explicit `Unspecified` asks to
/// restore legacy defaults. Match each interface at the same list index first
/// so duplicate legacy MAC entries retain independent settings, then fall back
/// to MAC for clients that reorder the list.
///
/// Other optional fields keep their existing full-replacement behavior. For
/// example, omitting `network_segment_type` removes that guard.
fn preserve_omitted_rpc_role_and_allocation(
    replacement: &mut rpc::ExpectedMachine,
    existing: Option<&ExpectedMachine>,
) -> bool {
    let Some(existing) = existing else {
        return false;
    };

    let mut inherited_host_bmc_policy = false;
    let effective_host_bmc = existing.effective_host_bmc();
    for (index, interface) in replacement.interfaces_mut().iter_mut().enumerate() {
        let mac_address = match interface.mac_address.as_deref() {
            None | Some("") => None,
            Some(mac) => {
                let Ok(mac) = mac.parse::<MacAddress>() else {
                    continue;
                };
                Some(mac)
            }
        };
        // A legacy client may round-trip an address without its newer role.
        // Recognize a stored loopback by MAC and address before falling
        // back to the physical declaration sharing that MAC.
        let loopback = interface.role == Some(rpc::ExpectedInterfaceRole::DpuLoopback as i32)
            || (interface.role.is_none()
                && existing.data.interfaces.iter().any(|stored| {
                    stored.role.is_dpu_loopback()
                        && stored.mac_address == mac_address
                        && stored.fixed_ip.is_some()
                        && stored.fixed_ip
                            == interface.fixed_ip.as_deref().and_then(|ip| ip.parse().ok())
                }));
        let matches_identity = |candidate: &&ExpectedInterface| {
            if candidate.role.is_dpu_loopback() != loopback {
                return false;
            }
            if loopback
                && candidate.fixed_ip.map(|ip| ip.is_ipv4())
                    != interface
                        .fixed_ip
                        .as_deref()
                        .and_then(|ip| ip.parse::<IpAddr>().ok())
                        .map(|ip| ip.is_ipv4())
            {
                return false;
            }
            if let Some(mac) = mac_address {
                candidate.mac_address == Some(mac)
            } else {
                candidate.mac_address.is_none()
                    && interface.physical_ifname.is_some()
                    && candidate.physical_ifname == interface.physical_ifname
            }
        };
        // HostBmc can be identified by Astra name alone on input. Its stored
        // identity is always the enclosing machine's BMC MAC.
        let existing_interface = if mac_address.is_none()
            && interface.role == Some(rpc::ExpectedInterfaceRole::HostBmc as i32)
        {
            Some(&effective_host_bmc)
        } else {
            existing
                .data
                .interfaces
                .get(index)
                .filter(matches_identity)
                .or_else(|| existing.data.interfaces.iter().find(matches_identity))
                .or_else(|| {
                    (mac_address == Some(existing.bmc_mac_address)).then_some(&effective_host_bmc)
                })
        };
        let Some(existing_interface) = existing_interface else {
            // A new interface has no stored value to preserve. Missing fields
            // retain their normal inference/default behavior.
            continue;
        };

        let preserve_role = interface.role.is_none();
        let preserve_ip_allocation = interface.ip_allocation.is_none();
        if preserve_role {
            interface.role = (!existing_interface.role.is_host())
                .then(|| rpc::ExpectedInterfaceRole::from(existing_interface.role) as i32);
            if !existing_interface.role.is_host() && interface.primary == Some(false) {
                // Older clients commonly send primary=false for every entry.
                // Once the stored DPU role is restored, that legacy field no
                // longer applies and must not make the payload invalid.
                interface.primary = None;
            }
        }
        if preserve_ip_allocation
            // An old client still controls legacy fixed/dynamic intent through
            // `fixed_ip`. Preserve a newer explicit policy only while that
            // legacy signal remains unchanged.
            && existing_interface.fixed_ip.is_some()
                == interface
                    .fixed_ip
                    .as_deref()
                    .is_some_and(|ip| !ip.is_empty())
        {
            interface.ip_allocation = existing_interface
                .ip_allocation
                .map(|policy| rpc::ExpectedInterfaceIpAllocation::from(policy) as i32);
            if interface.role == Some(rpc::ExpectedInterfaceRole::HostBmc as i32)
                && interface.ip_allocation.is_some()
            {
                inherited_host_bmc_policy = true;
            }
        }
    }
    inherited_host_bmc_policy
}

/// Preserve the request representation used by batch results and replace only
/// the ID with its parsed value. Older clients expect their payload back rather
/// than a model-normalized copy.
fn batch_result_with_id(mut machine: rpc::ExpectedMachine, id: Uuid) -> rpc::ExpectedMachine {
    machine.id = Some(::rpc::common::Uuid {
        value: id.to_string(),
    });
    machine
}

/// Helper function to sanitize expected machine and return parsed IDs (ID+MAC)
fn sanitize_expected_machine_and_get_ids(
    _api: &Api,
    request: rpc::ExpectedMachine,
    _is_update: bool,
) -> Result<(Uuid, MacAddress), CarbideError> {
    // Validate id is present
    let id = match &request.id {
        Some(uuid_val) => Uuid::parse_str(&uuid_val.value).map_err(|_| {
            CarbideError::InvalidArgument("invalid expected_machine id".to_string())
        })?,
        None => {
            return Err(CarbideError::InvalidArgument(
                "id is mandatory for batch operations".to_string(),
            ));
        }
    };

    // Validate bmc_mac_address is present and parseable
    if request.bmc_mac_address.is_empty() {
        return Err(CarbideError::InvalidArgument(
            "bmc_mac_address is mandatory".to_string(),
        ));
    }

    let parsed_mac: MacAddress = request
        .bmc_mac_address
        .parse::<MacAddress>()
        .map_err(CarbideError::from)?;

    // Validate duplicates in fallback DPU serial numbers
    if carbide_utils::has_duplicates(&request.fallback_dpu_serial_numbers) {
        return Err(CarbideError::InvalidArgument(
            "duplicate dpu serial number found".to_string(),
        ));
    }

    // Validate chassis serial format
    if !CHASSIS_SERIAL_REGEX.is_match(&request.chassis_serial_number) {
        return Err(CarbideError::InvalidArgument(format!(
            "chassis serial is not formatted properly {}",
            request.chassis_serial_number
        )));
    }

    Ok((id, parsed_mac))
}

/// Creates one expected machine inside an existing transaction (batch API).
async fn create_expected_machine(
    txn: &mut sqlx::PgConnection,
    common_pools: &CommonPools,
    machine: rpc::ExpectedMachine,
    id: Uuid,
    parsed_mac: MacAddress,
) -> Result<(rpc::ExpectedMachine, Vec<PreallocationSuccess>), CarbideError> {
    let result_machine = batch_result_with_id(machine.clone(), id);
    let overrides = LegacyHostBmcOverrides::try_from(&machine)?;
    let db_data: ExpectedMachineData = machine.try_into()?;

    let mut expected_machine = ExpectedMachine {
        id: Some(id),
        bmc_mac_address: parsed_mac,
        data: db_data,
    };

    normalize_host_bmc_configuration(&mut expected_machine, None, overrides)?;
    ExpectedMachineWrite::for_create(txn, common_pools, expected_machine)
        .await?
        .create(txn)
        .await?;

    Ok((result_machine, Vec::new()))
}

/// Updates one expected machine inside an existing transaction (batch API).
///
/// Fixed BMC and nested-interface addresses use the same safe reconciliation
/// as [`update`].
async fn update_expected_machine(
    txn: &mut sqlx::PgConnection,
    common_pools: &CommonPools,
    mut machine: rpc::ExpectedMachine,
    id: Uuid,
    parsed_mac: MacAddress,
    preallocator: &InterfacePreallocator<'_>,
) -> Result<(rpc::ExpectedMachine, Vec<PreallocationSuccess>), CarbideError> {
    let result_machine = batch_result_with_id(machine.clone(), id);
    let existing = db::expected_machine::find_for_update(
        &mut *txn,
        &ExpectedMachineRequest {
            id: Some(id),
            bmc_mac_address: Some(parsed_mac),
        },
    )
    .await?;
    ensure_bmc_mac_unchanged(existing.as_ref(), parsed_mac)?;
    let overrides = merge_omitted_interface_fields(&mut machine, existing.as_ref())?;
    let data: ExpectedMachineData = machine.try_into()?;

    let mut expected_machine = ExpectedMachine {
        id: Some(id),
        bmc_mac_address: parsed_mac,
        data,
    };
    normalize_host_bmc_configuration(&mut expected_machine, existing.as_ref(), overrides)?;
    let preallocations = ExpectedMachineWrite::prepare(txn, common_pools, expected_machine, None)
        .await?
        .update(txn, preallocator)
        .await?;

    Ok((result_machine, preallocations))
}

#[derive(Copy, Clone)]
enum BatchOperation {
    Create,
    Update,
}

impl BatchOperation {
    fn is_update(&self) -> bool {
        matches!(self, BatchOperation::Update)
    }
}

fn build_success_result(machine: rpc::ExpectedMachine) -> rpc::ExpectedMachineOperationResult {
    // Ensure the id is set in the returned machine payload.
    let id = machine
        .id
        .as_ref()
        .and_then(|u| Uuid::parse_str(&u.value).ok());

    rpc::ExpectedMachineOperationResult {
        id: id.map(|value| ::rpc::common::Uuid {
            value: value.to_string(),
        }),
        success: true,
        error_message: None,
        expected_machine: Some(machine),
    }
}

fn build_failure_result(id: Uuid, error_message: String) -> rpc::ExpectedMachineOperationResult {
    rpc::ExpectedMachineOperationResult {
        id: Some(::rpc::common::Uuid {
            value: id.to_string(),
        }),
        success: false,
        error_message: Some(error_message),
        expected_machine: None,
    }
}

async fn apply_operation(
    op: BatchOperation,
    txn: &mut sqlx::PgConnection,
    common_pools: &CommonPools,
    machine: rpc::ExpectedMachine,
    id: Uuid,
    parsed_mac: MacAddress,
    preallocator: &InterfacePreallocator<'_>,
) -> Result<(rpc::ExpectedMachine, Vec<PreallocationSuccess>), CarbideError> {
    match op {
        BatchOperation::Create => {
            create_expected_machine(txn, common_pools, machine, id, parsed_mac).await
        }
        BatchOperation::Update => {
            update_expected_machine(txn, common_pools, machine, id, parsed_mac, preallocator).await
        }
    }
}

async fn process_batch_operations(
    api: &Api,
    machines: Vec<rpc::ExpectedMachine>,
    accept_partial: bool,
    op: BatchOperation,
) -> Result<Vec<rpc::ExpectedMachineOperationResult>, CarbideError> {
    let preallocator = InterfacePreallocator::new(
        &api.instrumentation,
        api.runtime_config.retained_boot_interface_window,
    );
    let mut results = Vec::new();

    if accept_partial {
        for machine in machines {
            let request_id = machine
                .id
                .as_ref()
                .and_then(|u| Uuid::parse_str(&u.value).ok())
                .unwrap_or_else(Uuid::nil);

            let (id, parsed_mac) =
                match sanitize_expected_machine_and_get_ids(api, machine.clone(), op.is_update()) {
                    Ok(ids) => ids,
                    Err(e) => {
                        results.push(build_failure_result(
                            request_id,
                            format!("Validation failed: {}", e),
                        ));
                        continue;
                    }
                };

            let mut txn = match api.txn_begin().await {
                Ok(txn) => txn,
                Err(e) => {
                    results.push(build_failure_result(
                        id,
                        format!("Failed to begin transaction: {}", e),
                    ));
                    continue;
                }
            };

            match apply_operation(
                op,
                txn.as_pgconn(),
                &api.common_pools,
                machine,
                id,
                parsed_mac,
                &preallocator,
            )
            .await
            {
                Ok((result_machine, preallocations)) => match txn.commit().await {
                    Ok(_) => {
                        preallocator.record_committed(preallocations);
                        results.push(build_success_result(result_machine));
                    }
                    Err(e) => {
                        results.push(build_failure_result(id, format!("Failed to commit: {}", e)))
                    }
                },
                Err(e) => {
                    txn.rollback_or_log("expected-machine write after operation failure")
                        .await;
                    results.push(build_failure_result(id, format!("Operation failed: {}", e)));
                }
            }
        }

        return Ok(results);
    }

    let mut prepared = Vec::with_capacity(machines.len());
    for (request_index, machine) in machines.into_iter().enumerate() {
        let (id, parsed_mac) =
            sanitize_expected_machine_and_get_ids(api, machine.clone(), op.is_update())?;
        prepared.push((request_index, machine, id, parsed_mac));
    }
    if op.is_update() {
        // Every update locks its stored row before preserving fields omitted by
        // older clients. A stable order keeps overlapping all-or-nothing
        // batches from taking those row locks in opposite directions.
        prepared.sort_by_key(|(_, _, id, _)| *id);
    }

    let mut txn = api.txn_begin().await?;
    if op.is_update() && prepared.len() > 1 {
        db::expected_machine::lock_for_bulk_update(&mut txn).await?;
    }
    let mut ordered_results = Vec::with_capacity(prepared.len());
    let mut preallocations = Vec::new();

    for (request_index, machine, id, parsed_mac) in prepared {
        let (result_machine, operation_preallocations) = match apply_operation(
            op,
            txn.as_pgconn(),
            &api.common_pools,
            machine,
            id,
            parsed_mac,
            &preallocator,
        )
        .await
        {
            Ok(machine) => machine,
            Err(error) => {
                txn.rollback_or_log("expected-machine write after operation failure")
                    .await;
                return Err(error);
            }
        };
        preallocations.extend(operation_preallocations);
        ordered_results.push((request_index, build_success_result(result_machine)));
    }

    txn.commit().await?;

    preallocator.record_committed(preallocations);

    ordered_results.sort_by_key(|(request_index, _)| *request_index);
    Ok(ordered_results
        .into_iter()
        .map(|(_, result)| result)
        .collect())
}

/// Batch-create expected machines.
pub(crate) async fn create_expected_machines(
    api: &Api,
    request: tonic::Request<rpc::BatchExpectedMachineOperationRequest>,
) -> Result<tonic::Response<rpc::BatchExpectedMachineOperationResponse>, tonic::Status> {
    log_request_data(&request);

    let request = request.into_inner();
    let accept_partial = request.accept_partial_results;
    let machines = request
        .expected_machines
        .ok_or_else(|| CarbideError::InvalidArgument("expected_machines is required".to_string()))?
        .expected_machines;

    let results =
        process_batch_operations(api, machines, accept_partial, BatchOperation::Create).await?;

    Ok(tonic::Response::new(
        rpc::BatchExpectedMachineOperationResponse { results },
    ))
}

/// Batch-update expected machines. Static BMC IP handling matches single [`update`] for each row.
pub(crate) async fn update_expected_machines(
    api: &Api,
    request: tonic::Request<rpc::BatchExpectedMachineOperationRequest>,
) -> Result<tonic::Response<rpc::BatchExpectedMachineOperationResponse>, tonic::Status> {
    log_request_data(&request);

    let request = request.into_inner();
    let accept_partial = request.accept_partial_results;
    let machines = request
        .expected_machines
        .ok_or_else(|| CarbideError::InvalidArgument("expected_machines is required".to_string()))?
        .expected_machines;

    let results =
        process_batch_operations(api, machines, accept_partial, BatchOperation::Update).await?;

    Ok(tonic::Response::new(
        rpc::BatchExpectedMachineOperationResponse { results },
    ))
}

// Utility method called by `explore`. Not a grpc handler.
pub(super) async fn query(
    api: &Api,
    mac: MacAddress,
) -> Result<Option<ExpectedMachine>, CarbideError> {
    let mut expected =
        db::expected_machine::find_many_by_bmc_mac_address(api.pg_pool(), &[mac]).await?;

    Ok(expected.remove(&mac))
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use carbide_test_support::Outcome::{Fails, Yields};
    use carbide_test_support::{Case, Check, check_cases, check_values};

    use super::*;

    #[test]
    fn preserved_host_bmc_rejects_supplied_addresses_not_stored_ones() {
        use ::rpc::forge::{BmcIpAllocationType as Bmc, ExpectedInterfaceIpAllocation as Policy};

        let mac = "02:00:00:00:00:01";
        let address = "192.0.2.10";
        let preserved = rpc::ExpectedMachine {
            bmc_mac_address: mac.into(),
            chassis_serial_number: "BMC-POLICY".into(),
            host_nics: vec![rpc::ExpectedInterface {
                mac_address: Some(mac.into()),
                role: Some(rpc::ExpectedInterfaceRole::HostBmc as i32),
                logical_ifname: Some("bmc0".into()),
                ip_allocation: Some(Policy::Preserved as i32),
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut nested_conflict = preserved.clone();
        nested_conflict.host_nics[0].fixed_ip = Some(address.into());
        nested_conflict.bmc_ip_allocation = Some(Bmc::Preserved as i32);
        let mut legacy_conflict = preserved.clone();
        legacy_conflict.bmc_ip_address = Some(address.into());
        legacy_conflict.bmc_ip_allocation = Some(Bmc::Auto as i32);
        let mut inverse_conflict = nested_conflict.clone();
        inverse_conflict.host_nics[0].ip_allocation = Some(Policy::Fixed as i32);
        for (request, field) in [
            (nested_conflict, "fixed_ip"),
            (inverse_conflict, "fixed_ip"),
            (legacy_conflict.clone(), "bmc_ip_address"),
        ] {
            let error = parse_expected_machine_for_insert(request, None)
                .err()
                .expect("the supplied address conflicts with Preserved");
            assert!(
                matches!(error, CarbideError::InvalidArgument(ref message) if message.contains(field))
            );
        }

        let stored = parse_expected_machine_for_insert(preserved.clone(), None).unwrap();
        let mut echoed_policy = rpc::ExpectedMachine::from(stored.clone());
        echoed_policy.host_nics[0].ip_allocation = Some(Policy::Fixed as i32);
        echoed_policy.host_nics[0].fixed_ip = Some(address.into());
        echoed_policy.replace_host_nics = true;
        assert!(matches!(
            parse_expected_machine_for_insert(echoed_policy, Some(&stored)),
            Err(CarbideError::InvalidArgument(message)) if message.contains("fixed_ip")
        ));
        let mut changed_policy = rpc::ExpectedMachine::from(stored.clone());
        changed_policy.host_nics[0].ip_allocation = Some(Policy::Dynamic as i32);
        for (authoritative, expected) in [
            (false, BmcIpAllocationType::Dynamic),
            (true, BmcIpAllocationType::Preserved),
        ] {
            changed_policy.replace_host_nics = authoritative;
            let replay =
                parse_expected_machine_for_insert(changed_policy.clone(), Some(&stored)).unwrap();
            assert_eq!(replay.data.bmc_ip_allocation, expected);
            assert_eq!(
                replay.data.interfaces[0].ip_allocation,
                Some(expected.resolved(false))
            );
        }
        // The legacy CLI for an ID-less machine echoes the projected HostBmc
        // when only --bmc-ip-allocation and --bmc-ip-address were supplied.
        let mut legacy_cli = rpc::ExpectedMachine::from(stored.clone());
        legacy_cli.host_nics[0].primary = Some(false);
        legacy_cli.bmc_ip_allocation = Some(Bmc::Fixed as i32);
        legacy_cli.bmc_ip_address = Some(address.into());
        let mut renamed = legacy_cli.clone();
        renamed.host_nics[0].logical_ifname = Some("bmc1".into());
        assert!(matches!(
            parse_expected_machine_for_insert(renamed, Some(&stored)),
            Err(CarbideError::InvalidArgument(message)) if message.contains("bmc_ip_address")
        ));
        // Explicitly replacing the interface list is not such an echo.
        let mut supplied = legacy_cli.clone();
        supplied.replace_host_nics = true;
        assert!(matches!(
            parse_expected_machine_for_insert(supplied, Some(&stored)),
            Err(CarbideError::InvalidArgument(message)) if message.contains("bmc_ip_address")
        ));
        let explicit_fixed = parse_expected_machine_for_insert(legacy_cli, Some(&stored)).unwrap();
        assert_eq!(
            explicit_fixed.data.bmc_ip_address,
            Some(address.parse().unwrap())
        );
        assert_eq!(
            explicit_fixed.data.bmc_ip_allocation,
            BmcIpAllocationType::Fixed
        );
        // An old client can also omit the nested policy entirely.
        legacy_conflict.host_nics[0].ip_allocation = None;
        let fixed = parse_expected_machine_for_insert(legacy_conflict, Some(&stored)).unwrap();
        assert_eq!(fixed.data.bmc_ip_address, Some(address.parse().unwrap()));
        assert_eq!(fixed.data.bmc_ip_allocation, BmcIpAllocationType::Auto);

        // Conversely, the old fixed address can be echoed by a client that is
        // switching to nested Preserved. Do not mistake it for a new address.
        let mut echoed = preserved;
        echoed.bmc_ip_address = Some(address.into());
        let mut authoritative = echoed.clone();
        authoritative.replace_host_nics = true;
        assert!(matches!(
            parse_expected_machine_for_insert(authoritative, Some(&fixed)),
            Err(CarbideError::InvalidArgument(message)) if message.contains("bmc_ip_address")
        ));
        let updated = parse_expected_machine_for_insert(echoed, Some(&fixed)).unwrap();
        assert_eq!(updated.data.bmc_ip_address, None);
        assert_eq!(
            updated.data.bmc_ip_allocation,
            BmcIpAllocationType::Preserved
        );
    }

    #[test]
    fn legacy_fixed_override_wins_over_nested_retained_address() {
        let mac = "02:00:00:00:00:01";
        let address = "192.0.2.10";
        let request = rpc::ExpectedMachine {
            bmc_mac_address: mac.into(),
            chassis_serial_number: "LEGACY-BMC-1".into(),
            bmc_ip_address: Some(address.into()),
            bmc_ip_allocation: Some(rpc::BmcIpAllocationType::Fixed as i32),
            host_nics: vec![rpc::ExpectedInterface {
                mac_address: Some(mac.into()),
                role: Some(rpc::ExpectedInterfaceRole::HostBmc as i32),
                ip_allocation: Some(rpc::ExpectedInterfaceIpAllocation::Retained as i32),
                fixed_ip: Some(address.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let result = parse_expected_machine_for_insert(request, None).unwrap();
        assert_eq!(result.data.bmc_ip_address, Some(address.parse().unwrap()));
        assert_eq!(result.data.bmc_ip_allocation, BmcIpAllocationType::Fixed);
    }

    #[test]
    fn legacy_preserved_bmc_export_keeps_the_host_nic_on_replacement() {
        let mac = "02:00:00:00:00:01".parse().unwrap();
        let legacy_nic = ExpectedInterface {
            mac_address: Some(mac),
            physical_ifname: Some("C1-1-L1".into()),
            logical_ifname: Some("host0".into()),
            nic_type: Some("onboard".into()),
            ip_allocation: Some(ExpectedInterfaceIpAllocation::Dynamic),
            ..Default::default()
        };
        let stored = ExpectedMachine {
            id: None,
            bmc_mac_address: mac,
            data: ExpectedMachineData {
                interfaces: vec![legacy_nic.clone()],
                serial_number: "OLD-BMC".into(),
                bmc_ip_allocation: BmcIpAllocationType::Preserved,
                ..Default::default()
            },
        };
        let mut exported = rpc::ExpectedMachine::from(stored.clone());
        assert_eq!(
            exported.host_nics,
            [rpc::ExpectedInterface::from(legacy_nic)]
        );
        assert_eq!(
            exported.bmc_ip_allocation,
            Some(rpc::BmcIpAllocationType::Preserved as i32)
        );
        // REST cannot echo the top-level policy. A supplied address still
        // changes the BMC to inferred Fixed, without modifying the Host.
        exported.replace_host_nics = true;
        exported.bmc_ip_allocation = None;
        for (address, expected) in [
            (None, BmcIpAllocationType::Preserved),
            (Some("192.0.2.20"), BmcIpAllocationType::Auto),
        ] {
            exported.bmc_ip_address = address.map(str::to_string);
            let replay =
                parse_expected_machine_for_insert(exported.clone(), Some(&stored)).unwrap();
            validate_expected_machine_for_insert(&replay).unwrap();
            assert_eq!(replay.data.interfaces, stored.data.interfaces);
            assert_eq!(replay.data.bmc_ip_allocation, expected);
            assert_eq!(
                replay.data.bmc_ip_address,
                address.map(|ip| ip.parse().unwrap())
            );
        }
    }

    #[test]
    fn legacy_primary_host_and_preserved_bmc_survive_inventory_replacement() {
        use ::rpc::forge::BmcIpAllocationType as Bmc;

        let mac = "02:00:00:00:00:01".parse().unwrap();
        let primary = ExpectedInterface {
            mac_address: Some(mac),
            primary: Some(true),
            ip_allocation: Some(ExpectedInterfaceIpAllocation::Dynamic),
            ..Default::default()
        };
        let legacy = ExpectedMachine {
            id: None,
            bmc_mac_address: mac,
            data: ExpectedMachineData {
                interfaces: vec![primary.clone()],
                serial_number: "OLD-PRIMARY".into(),
                ..Default::default()
            },
        };
        // An existing Host may keep this MAC while its BMC policy changes.
        let mut set_policy = rpc::ExpectedMachine::from(legacy.clone());
        set_policy.bmc_ip_allocation = Some(Bmc::Preserved as i32);
        let stored = parse_expected_machine_for_insert(set_policy, Some(&legacy)).unwrap();
        let mut exported = rpc::ExpectedMachine::from(stored.clone());
        assert_eq!(exported.host_nics, [rpc::ExpectedInterface::from(primary)]);
        assert_eq!(exported.bmc_ip_allocation, Some(Bmc::Preserved as i32));

        exported.replace_host_nics = true;
        for (policy, expected) in [
            (Some(Bmc::Preserved), BmcIpAllocationType::Preserved),
            // REST inventory cannot echo the top-level policy.
            (None, BmcIpAllocationType::Preserved),
            (Some(Bmc::Auto), BmcIpAllocationType::Auto),
        ] {
            exported.bmc_ip_allocation = policy.map(|policy| policy as i32);
            let replay =
                parse_expected_machine_for_insert(exported.clone(), Some(&stored)).unwrap();
            assert_eq!(replay.data.interfaces, stored.data.interfaces);
            assert_eq!(replay.data.declared_primary_mac(), Some(mac));
            assert_eq!(replay.data.bmc_ip_allocation, expected);
        }

        // Removing the primary declaration reinstates the usual replacement default.
        exported.host_nics.clear();
        exported.bmc_ip_allocation = None;
        let replay = parse_expected_machine_for_insert(exported, Some(&stored)).unwrap();
        assert_eq!(replay.data.declared_primary_mac(), None);
        assert_eq!(replay.data.bmc_ip_allocation, BmcIpAllocationType::Auto);
    }

    #[test]
    fn fixed_addresses_must_identify_a_single_interface() {
        let bmc_mac_address: MacAddress = "7A:7B:7C:7D:7E:83".parse().unwrap();
        let interface_mac_address: MacAddress = "7A:7B:7C:7D:7E:84".parse().unwrap();
        let is_valid = |data| {
            validate_expected_machine_for_insert(&ExpectedMachine {
                id: None,
                bmc_mac_address,
                data,
            })
            .is_ok()
        };

        // Each row reports (accepted as bmc_ip_address, accepted as fixed_ip).
        check_values(
            [
                Check {
                    scenario: "IPv4 unicast",
                    input: "192.0.2.83",
                    expect: (true, true),
                },
                Check {
                    scenario: "IPv6 unicast",
                    input: "2001:db8::83",
                    expect: (true, true),
                },
                Check {
                    scenario: "IPv4 unspecified",
                    input: "0.0.0.0",
                    expect: (false, false),
                },
                Check {
                    scenario: "IPv6 unspecified",
                    input: "::",
                    expect: (false, false),
                },
                Check {
                    scenario: "IPv4 limited broadcast",
                    input: "255.255.255.255",
                    expect: (false, false),
                },
                Check {
                    scenario: "multicast",
                    input: "224.0.0.1",
                    expect: (false, false),
                },
                Check {
                    scenario: "IPv4-mapped unspecified",
                    input: "::ffff:0.0.0.0",
                    expect: (false, false),
                },
            ],
            |address| {
                let address: IpAddr = address.parse().unwrap();
                let bmc_ip_address = is_valid(ExpectedMachineData {
                    bmc_ip_address: Some(address),
                    ..Default::default()
                });
                let fixed_ip = is_valid(ExpectedMachineData {
                    interfaces: vec![ExpectedInterface {
                        mac_address: Some(interface_mac_address),
                        fixed_ip: Some(address),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
                (bmc_ip_address, fixed_ip)
            },
        );
    }

    /// The control-plane designation requires an address NICo knows up front on
    /// every interface that must answer while the control plane is down. The
    /// rows cover the boundary: the designation off, each constrained role
    /// resolving to `Dynamic` (explicitly and by default), each constrained
    /// role resolving away from `Dynamic`, and an unconstrained host NIC.
    #[test]
    fn retain_hbn_config_on_boot_designation_requires_non_dynamic_management_addresses() {
        let mac: MacAddress = "7A:7B:7C:7D:7E:85".parse().unwrap();
        check_cases(
            [
                Case {
                    scenario: "undesignated machine keeps a dynamic DPU BMC",
                    input: (None, ExpectedInterfaceRole::DpuBmc, None, false),
                    expect: Yields(()),
                },
                Case {
                    scenario: "designation removed keeps a dynamic DPU BMC",
                    input: (Some(false), ExpectedInterfaceRole::DpuBmc, None, false),
                    expect: Yields(()),
                },
                Case {
                    scenario: "host BMC defaults to retained",
                    input: (Some(true), ExpectedInterfaceRole::HostBmc, None, false),
                    expect: Yields(()),
                },
                Case {
                    scenario: "host BMC explicitly dynamic",
                    input: (
                        Some(true),
                        ExpectedInterfaceRole::HostBmc,
                        Some(ExpectedInterfaceIpAllocation::Dynamic),
                        false,
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "DPU BMC defaults to dynamic",
                    input: (Some(true), ExpectedInterfaceRole::DpuBmc, None, false),
                    expect: Fails,
                },
                Case {
                    scenario: "DPU OS defaults to dynamic",
                    input: (Some(true), ExpectedInterfaceRole::DpuOs, None, false),
                    expect: Fails,
                },
                Case {
                    scenario: "DPU OS with a fixed address",
                    input: (Some(true), ExpectedInterfaceRole::DpuOs, None, true),
                    expect: Yields(()),
                },
                Case {
                    scenario: "DPU BMC explicitly retained",
                    input: (
                        Some(true),
                        ExpectedInterfaceRole::DpuBmc,
                        Some(ExpectedInterfaceIpAllocation::Retained),
                        false,
                    ),
                    expect: Yields(()),
                },
                Case {
                    scenario: "DPU OS explicitly preserved",
                    input: (
                        Some(true),
                        ExpectedInterfaceRole::DpuOs,
                        Some(ExpectedInterfaceIpAllocation::Preserved),
                        false,
                    ),
                    expect: Yields(()),
                },
                Case {
                    scenario: "host data NIC stays unconstrained",
                    input: (Some(true), ExpectedInterfaceRole::Host, None, false),
                    expect: Yields(()),
                },
            ],
            |(retain_hbn_config_on_boot, role, ip_allocation, fixed)| {
                // `normalize_host_bmc` syncs the compatibility columns before
                // this validator runs, so mirror a Host BMC declaration onto
                // them here rather than leaving them at their default.
                let bmc_ip_allocation = if role.is_host_bmc() {
                    ip_allocation.map_or(BmcIpAllocationType::Auto, Into::into)
                } else {
                    BmcIpAllocationType::Auto
                };
                validate_retain_hbn_config_on_boot_designation(&ExpectedMachine {
                    id: None,
                    bmc_mac_address: mac,
                    data: ExpectedMachineData {
                        bmc_ip_allocation,
                        // Isolate the allocation rule from the DPU declaration
                        // requirement, which a separate test covers.
                        dpu_policy: HostDpuPolicy::Ignore,
                        host_lifecycle_profile: model::expected_machine::HostLifecycleProfile {
                            disable_lockdown: None,
                            retain_hbn_config_on_boot,
                        },
                        interfaces: vec![ExpectedInterface {
                            mac_address: Some(mac),
                            role,
                            ip_allocation,
                            fixed_ip: fixed.then(|| "192.0.2.85".parse().unwrap()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                })
                .map_err(drop)
            },
        );
    }

    /// A DPU interface that is never declared takes a dynamic lease when its MAC
    /// first appears through DHCP, which the allocation rule above would never
    /// see. A designated machine must declare both DPU roles, unless its
    /// `dpu_policy` attaches no DPU at all.
    #[test]
    fn retain_hbn_config_on_boot_designation_requires_declared_dpu_interfaces() {
        let mac: MacAddress = "7A:7B:7C:7D:7E:87".parse().unwrap();
        let declare = |roles: &[ExpectedInterfaceRole]| {
            roles
                .iter()
                .map(|role| ExpectedInterface {
                    mac_address: Some(mac),
                    role: *role,
                    ip_allocation: Some(ExpectedInterfaceIpAllocation::Retained),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        };
        check_cases(
            [
                Case {
                    scenario: "managed DPU with both roles declared",
                    input: (
                        Some(true),
                        HostDpuPolicy::Manage,
                        vec![ExpectedInterfaceRole::DpuBmc, ExpectedInterfaceRole::DpuOs],
                    ),
                    expect: Yields(()),
                },
                Case {
                    scenario: "managed DPU declaring neither role",
                    input: (Some(true), HostDpuPolicy::Manage, Vec::new()),
                    expect: Fails,
                },
                Case {
                    scenario: "managed DPU missing the DPU OS declaration",
                    input: (
                        Some(true),
                        HostDpuPolicy::Manage,
                        vec![ExpectedInterfaceRole::DpuBmc],
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "managed DPU missing the DPU BMC declaration",
                    input: (
                        Some(true),
                        HostDpuPolicy::Manage,
                        vec![ExpectedInterfaceRole::DpuOs],
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "NIC-mode DPU still attaches hardware",
                    input: (Some(true), HostDpuPolicy::Nic, Vec::new()),
                    expect: Fails,
                },
                Case {
                    scenario: "no DPU attached has nothing to declare",
                    input: (Some(true), HostDpuPolicy::Ignore, Vec::new()),
                    expect: Yields(()),
                },
                Case {
                    scenario: "undesignated machine is unconstrained",
                    input: (None, HostDpuPolicy::Manage, Vec::new()),
                    expect: Yields(()),
                },
            ],
            |(retain_hbn_config_on_boot, dpu_policy, roles)| {
                validate_retain_hbn_config_on_boot_designation(&ExpectedMachine {
                    id: None,
                    bmc_mac_address: mac,
                    data: ExpectedMachineData {
                        dpu_policy,
                        host_lifecycle_profile: model::expected_machine::HostLifecycleProfile {
                            disable_lockdown: None,
                            retain_hbn_config_on_boot,
                        },
                        interfaces: declare(&roles),
                        ..Default::default()
                    },
                })
                .map_err(drop)
            },
        );
    }

    /// A Host BMC declared only through the legacy `bmc_ip_allocation` and
    /// `bmc_ip_address` columns never reaches `interfaces`, so the designation
    /// check has to resolve it from the compatibility columns. Without this,
    /// an explicit legacy `Dynamic` is stored on a control-plane machine.
    #[test]
    fn retain_hbn_config_on_boot_designation_checks_legacy_host_bmc_columns() {
        let mac: MacAddress = "7A:7B:7C:7D:7E:86".parse().unwrap();
        check_cases(
            [
                Case {
                    scenario: "legacy dynamic host BMC with no interface entry",
                    input: (Some(true), BmcIpAllocationType::Dynamic, false),
                    expect: Fails,
                },
                Case {
                    scenario: "omitted legacy allocation resolves to retained",
                    input: (Some(true), BmcIpAllocationType::Auto, false),
                    expect: Yields(()),
                },
                Case {
                    scenario: "legacy retained host BMC",
                    input: (Some(true), BmcIpAllocationType::Retained, false),
                    expect: Yields(()),
                },
                Case {
                    scenario: "legacy fixed host BMC with an address",
                    input: (Some(true), BmcIpAllocationType::Fixed, true),
                    expect: Yields(()),
                },
                Case {
                    scenario: "undesignated machine keeps a legacy dynamic host BMC",
                    input: (None, BmcIpAllocationType::Dynamic, false),
                    expect: Yields(()),
                },
            ],
            |(retain_hbn_config_on_boot, bmc_ip_allocation, addressed)| {
                validate_retain_hbn_config_on_boot_designation(&ExpectedMachine {
                    id: None,
                    bmc_mac_address: mac,
                    data: ExpectedMachineData {
                        bmc_ip_allocation,
                        bmc_ip_address: addressed.then(|| "192.0.2.86".parse().unwrap()),
                        dpu_policy: HostDpuPolicy::Ignore,
                        host_lifecycle_profile: model::expected_machine::HostLifecycleProfile {
                            disable_lockdown: None,
                            retain_hbn_config_on_boot,
                        },
                        interfaces: Vec::new(),
                        ..Default::default()
                    },
                })
                .map_err(drop)
            },
        );
    }

    #[test]
    fn patch_selected_optional_fields_require_values() {
        check_cases(
            [
                Case {
                    scenario: "selected BMC address cannot be absent",
                    input: ("bmc_ip_address", rpc::ExpectedMachine::default()),
                    expect: Fails,
                },
                Case {
                    scenario: "invalid BMC address cannot silently clear the old one",
                    input: (
                        "bmc_ip_address",
                        rpc::ExpectedMachine {
                            bmc_ip_address: Some("invalid".to_string()),
                            ..Default::default()
                        },
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "explicit empty BMC address is accepted",
                    input: (
                        "bmc_ip_address",
                        rpc::ExpectedMachine {
                            bmc_ip_address: Some(String::new()),
                            ..Default::default()
                        },
                    ),
                    expect: Yields(()),
                },
                Case {
                    scenario: "selected DPF flag cannot be absent",
                    input: ("is_dpf_enabled", rpc::ExpectedMachine::default()),
                    expect: Fails,
                },
                Case {
                    scenario: "selected ingestion pause cannot be absent",
                    input: (
                        "default_pause_ingestion_and_poweron",
                        rpc::ExpectedMachine::default(),
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "selected credential retention cannot be absent",
                    input: ("bmc_retain_credentials", rpc::ExpectedMachine::default()),
                    expect: Fails,
                },
                Case {
                    scenario: "selected DPU policy cannot be absent",
                    input: ("dpu_mode", rpc::ExpectedMachine::default()),
                    expect: Fails,
                },
                Case {
                    scenario: "selected BMC allocation cannot be absent",
                    input: ("bmc_ip_allocation", rpc::ExpectedMachine::default()),
                    expect: Fails,
                },
                Case {
                    scenario: "unknown DPU policy cannot silently reset to the default",
                    input: (
                        "dpu_mode",
                        rpc::ExpectedMachine {
                            dpu_mode: Some(i32::MAX),
                            ..Default::default()
                        },
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "unknown BMC allocation cannot silently reset to the default",
                    input: (
                        "bmc_ip_allocation",
                        rpc::ExpectedMachine {
                            bmc_ip_allocation: Some(i32::MAX),
                            ..Default::default()
                        },
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "unselected policy values are ignored",
                    input: (
                        "metadata.description",
                        rpc::ExpectedMachine {
                            dpu_mode: Some(i32::MAX),
                            bmc_ip_allocation: Some(i32::MAX),
                            ..Default::default()
                        },
                    ),
                    expect: Yields(()),
                },
                Case {
                    scenario: "selected lockdown flag cannot be absent",
                    input: (
                        "host_lifecycle_profile.disable_lockdown",
                        rpc::ExpectedMachine {
                            host_lifecycle_profile: Some(rpc::HostLifecycleProfile::default()),
                            ..Default::default()
                        },
                    ),
                    expect: Fails,
                },
            ],
            |(path, patch)| {
                ExpectedMachinePatch::try_from(rpc::PatchExpectedMachineRequest {
                    expected_machine: Some(rpc::ExpectedMachine {
                        id: Some(::rpc::common::Uuid {
                            value: Uuid::nil().to_string(),
                        }),
                        ..patch
                    }),
                    update_mask: Some(prost_types::FieldMask {
                        paths: vec![path.to_string()],
                    }),
                })
                .map(drop)
                .map_err(drop)
            },
        );
    }

    #[test]
    fn test_chassis_serial_regex() {
        assert!(CHASSIS_SERIAL_REGEX.is_match("ABC123"));
        assert!(CHASSIS_SERIAL_REGEX.is_match("ABC-123"));
        assert!(CHASSIS_SERIAL_REGEX.is_match("ABC_123"));
        assert!(CHASSIS_SERIAL_REGEX.is_match("DELL-R740-12345"));
        assert!(CHASSIS_SERIAL_REGEX.is_match("A495122X5503847"));

        assert!(!CHASSIS_SERIAL_REGEX.is_match("ABC"));
        assert!(!CHASSIS_SERIAL_REGEX.is_match("ABC 123"));
        assert!(!CHASSIS_SERIAL_REGEX.is_match("A495122X5503847\r"));
        assert!(!CHASSIS_SERIAL_REGEX.is_match("ABC.123"));

        let too_long = "A".repeat(33);
        assert!(!CHASSIS_SERIAL_REGEX.is_match(&too_long));
    }

    #[test]
    fn expected_interface_primary_is_host_only() {
        check_values(
            [
                Check {
                    scenario: "Host may be primary",
                    input: (
                        model::expected_machine::ExpectedInterfaceRole::Host,
                        Some(true),
                    ),
                    expect: true,
                },
                Check {
                    scenario: "Host may be secondary",
                    input: (
                        model::expected_machine::ExpectedInterfaceRole::Host,
                        Some(false),
                    ),
                    expect: true,
                },
                Check {
                    scenario: "DPU OS derives primary behavior from its role",
                    input: (model::expected_machine::ExpectedInterfaceRole::DpuOs, None),
                    expect: true,
                },
                Check {
                    scenario: "DPU BMC derives primary behavior from its role",
                    input: (model::expected_machine::ExpectedInterfaceRole::DpuBmc, None),
                    expect: true,
                },
                Check {
                    scenario: "DPU OS cannot override primary behavior",
                    input: (
                        model::expected_machine::ExpectedInterfaceRole::DpuOs,
                        Some(false),
                    ),
                    expect: false,
                },
                Check {
                    scenario: "DPU BMC cannot override primary behavior",
                    input: (
                        model::expected_machine::ExpectedInterfaceRole::DpuBmc,
                        Some(true),
                    ),
                    expect: false,
                },
            ],
            |(role, primary)| {
                validate_expected_interface_role_and_allocation(&[ExpectedInterface {
                    mac_address: Some("AA:BB:CC:DD:EE:FF".parse().unwrap()),
                    role,
                    primary,
                    ..Default::default()
                }])
                .is_ok()
            },
        );
    }

    #[test]
    fn duplicate_expected_interface_macs_require_matching_roles() {
        let shared_mac: MacAddress = "7A:7B:7C:7D:7E:81".parse().unwrap();
        let other_mac: MacAddress = "7A:7B:7C:7D:7E:82".parse().unwrap();
        let interface = |mac_address, role| ExpectedInterface {
            mac_address: Some(mac_address),
            role,
            ..Default::default()
        };
        let fixed_host = |fixed_ip| ExpectedInterface {
            mac_address: Some(shared_mac),
            fixed_ip: Some(fixed_ip),
            ..Default::default()
        };

        check_values(
            [
                Check {
                    scenario: "legacy Host dual-stack reservations",
                    input: vec![
                        fixed_host("192.0.2.81".parse().unwrap()),
                        fixed_host("2001:db8::81".parse().unwrap()),
                    ],
                    expect: true,
                },
                Check {
                    scenario: "same DPU OS role",
                    input: vec![
                        interface(
                            shared_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuOs,
                        ),
                        interface(
                            shared_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuOs,
                        ),
                    ],
                    expect: true,
                },
                Check {
                    scenario: "different MACs may use different roles",
                    input: vec![
                        interface(
                            shared_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuOs,
                        ),
                        interface(
                            other_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuBmc,
                        ),
                    ],
                    expect: true,
                },
                Check {
                    scenario: "DPU OS then DPU BMC",
                    input: vec![
                        interface(
                            shared_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuOs,
                        ),
                        interface(
                            shared_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuBmc,
                        ),
                    ],
                    expect: false,
                },
                Check {
                    scenario: "DPU BMC then DPU OS",
                    input: vec![
                        interface(
                            shared_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuBmc,
                        ),
                        interface(
                            shared_mac,
                            model::expected_machine::ExpectedInterfaceRole::DpuOs,
                        ),
                    ],
                    expect: false,
                },
            ],
            |interfaces| validate_expected_interface_role_and_allocation(&interfaces).is_ok(),
        );
    }

    #[test]
    fn omitted_role_preserves_loopback_identity_with_shared_mac() {
        let mac: MacAddress = "02:00:00:00:00:20".parse().unwrap();
        let existing = ExpectedMachine {
            id: None,
            bmc_mac_address: "02:00:00:00:00:01".parse().unwrap(),
            data: ExpectedMachineData {
                interfaces: vec![
                    ExpectedInterface {
                        mac_address: Some(mac),
                        role: model::expected_machine::ExpectedInterfaceRole::DpuOs,
                        fixed_ip: Some("192.0.2.20".parse().unwrap()),
                        ..Default::default()
                    },
                    ExpectedInterface {
                        mac_address: Some(mac),
                        role: model::expected_machine::ExpectedInterfaceRole::DpuLoopback,
                        fixed_ip: Some("198.51.100.20".parse().unwrap()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        };
        // Legacy clients can reorder entries and omit the role. The loopback
        // address must not inherit the OS role just because the MAC matches.
        let mut replacement = rpc::ExpectedMachine {
            host_nics: ["198.51.100.20", "192.0.2.20"]
                .map(|address| rpc::ExpectedInterface {
                    mac_address: Some(mac.to_string()),
                    fixed_ip: Some(address.to_string()),
                    primary: Some(false),
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        };
        preserve_omitted_rpc_role_and_allocation(&mut replacement, Some(&existing));
        assert_eq!(
            replacement.host_nics[0].role,
            Some(rpc::ExpectedInterfaceRole::DpuLoopback as i32)
        );
        assert_eq!(replacement.host_nics[0].primary, None);
        assert_eq!(
            replacement.host_nics[1].role,
            Some(rpc::ExpectedInterfaceRole::DpuOs as i32)
        );
    }

    #[test]
    fn omitted_role_and_allocation_are_preserved_per_list_entry() {
        let mac_address: MacAddress = "7A:7B:7C:7D:7E:91".parse().unwrap();
        let existing = ExpectedMachine {
            id: Some(Uuid::new_v4()),
            bmc_mac_address: "7A:7B:7C:7D:7E:90".parse().unwrap(),
            data: ExpectedMachineData {
                interfaces: vec![
                    ExpectedInterface {
                        mac_address: Some(mac_address),
                        role: model::expected_machine::ExpectedInterfaceRole::DpuBmc,
                        ip_allocation: Some(
                            model::expected_machine::ExpectedInterfaceIpAllocation::Retained,
                        ),
                        network_segment_type: Some(
                            model::network_segment::NetworkSegmentType::Underlay,
                        ),
                        ..Default::default()
                    },
                    ExpectedInterface {
                        mac_address: Some(mac_address),
                        role: model::expected_machine::ExpectedInterfaceRole::DpuBmc,
                        ip_allocation: Some(
                            model::expected_machine::ExpectedInterfaceIpAllocation::Dynamic,
                        ),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        };
        let mut replacement = rpc::ExpectedMachine {
            host_nics: vec![
                rpc::ExpectedInterface {
                    mac_address: Some(mac_address.to_string()),
                    primary: Some(false),
                    ..Default::default()
                },
                rpc::ExpectedInterface {
                    mac_address: Some(mac_address.to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        preserve_omitted_rpc_role_and_allocation(&mut replacement, Some(&existing));

        assert_eq!(
            replacement.host_nics[0].role,
            Some(rpc::ExpectedInterfaceRole::DpuBmc as i32),
        );
        assert_eq!(
            replacement.host_nics[0].ip_allocation,
            Some(rpc::ExpectedInterfaceIpAllocation::Retained as i32),
        );
        assert_eq!(replacement.host_nics[0].primary, None);
        assert_eq!(replacement.host_nics[0].network_segment_type, None);
        assert_eq!(
            replacement.host_nics[1].role,
            Some(rpc::ExpectedInterfaceRole::DpuBmc as i32),
        );
        assert_eq!(
            replacement.host_nics[1].ip_allocation,
            Some(rpc::ExpectedInterfaceIpAllocation::Dynamic as i32),
        );
        let parsed: ExpectedMachineData = replacement.try_into().unwrap();
        assert!(validate_expected_interface_role_and_allocation(&parsed.interfaces).is_ok());
    }

    /// Export must preserve the positions used to inherit policies from
    /// indistinguishable same-MAC DPU declarations on an inventory replay.
    #[test]
    fn export_replay_retains_both_same_mac_dpu_policies_after_host_bmc() {
        let bmc = "7A:7B:7C:7D:7E:90".parse().unwrap();
        let dpu = "7A:7B:7C:7D:7E:91".parse().unwrap();
        let policies = [
            ExpectedInterfaceIpAllocation::Dynamic,
            ExpectedInterfaceIpAllocation::Preserved,
        ];
        let existing = ExpectedMachine {
            id: Some(Uuid::new_v4()),
            bmc_mac_address: bmc,
            data: ExpectedMachineData {
                interfaces: std::iter::once(ExpectedInterface {
                    mac_address: Some(bmc),
                    role: ExpectedInterfaceRole::HostBmc,
                    ..Default::default()
                })
                .chain(policies.map(|policy| ExpectedInterface {
                    mac_address: Some(dpu),
                    role: ExpectedInterfaceRole::DpuOs,
                    ip_allocation: Some(policy),
                    ..Default::default()
                }))
                .collect(),
                ..Default::default()
            },
        };
        let mut replay: rpc::ExpectedMachine = existing.clone().into();
        for entry in &mut replay.host_nics {
            entry.ip_allocation = None;
        }
        preserve_omitted_rpc_role_and_allocation(&mut replay, Some(&existing));
        let restored: Vec<_> = replay
            .host_nics
            .iter()
            .filter(|entry| entry.role == Some(rpc::ExpectedInterfaceRole::DpuOs as i32))
            .map(|entry| entry.ip_allocation)
            .collect();
        assert_eq!(
            restored,
            policies.map(|p| Some(rpc::ExpectedInterfaceIpAllocation::from(p) as i32))
        );
    }

    #[test]
    fn omitted_dpu_role_does_not_hide_primary_true() {
        let mac_address: MacAddress = "7A:7B:7C:7D:7E:93".parse().unwrap();
        let existing = ExpectedMachine {
            id: Some(Uuid::new_v4()),
            bmc_mac_address: "7A:7B:7C:7D:7E:92".parse().unwrap(),
            data: ExpectedMachineData {
                interfaces: vec![ExpectedInterface {
                    mac_address: Some(mac_address),
                    role: model::expected_machine::ExpectedInterfaceRole::DpuBmc,
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        let mut replacement = rpc::ExpectedMachine {
            host_nics: vec![rpc::ExpectedInterface {
                mac_address: Some(mac_address.to_string()),
                primary: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        };

        preserve_omitted_rpc_role_and_allocation(&mut replacement, Some(&existing));

        assert_eq!(
            replacement.host_nics[0].role,
            Some(rpc::ExpectedInterfaceRole::DpuBmc as i32),
        );
        assert_eq!(replacement.host_nics[0].primary, Some(true));
        let parsed: ExpectedMachineData = replacement.try_into().unwrap();
        assert!(validate_expected_interface_role_and_allocation(&parsed.interfaces).is_err());
    }
}
