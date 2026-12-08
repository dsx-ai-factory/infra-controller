// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Allocate one loopback for each VPC reached while rendering a DPU's network configuration.

use std::collections::HashMap;
use std::net::IpAddr;

use carbide_resource_pool::{
    Allocation, ResourcePoolBackendError, ResourcePoolRegistryError, ResourcePoolWithBackend,
};
use carbide_uuid::machine::{DpuMachineId, HostMachineId};
use carbide_uuid::vpc::VpcId;
use db::machine::MachineCreationIdentity;
use model::instance::snapshot::InstanceSnapshot;
use model::machine::{DpuMachine, HostMachine, ManagedHostState, ManagedHostStateSnapshot};
use model::resource_pool::OwnerType;
use model::vpc::VpcDpuLoopback;
use tokio::time::Instant;

use crate::CarbideError;
use crate::api::Api;
use crate::errors::CarbideResult;

/// The Admin VPC belongs to the DPU. Tenant and service memberships come from
/// the Instance, whose configuration must still match when we attach a provider grant.
pub(crate) enum LoopbackInterface<'a> {
    /// The DPU's Admin segment selects this VPC independently of its Instance.
    Admin {
        /// A complete Admin IPv6 interface can publish an IPv6 loopback.
        ipv6: bool,
    },
    /// A host-facing port selects this VPC from the Instance's tenant network.
    Tenant {
        instance: &'a InstanceSnapshot,
        host: &'a HostMachine,
        uses_device_locator: bool,
    },
    /// An active service endpoint on this DPU selects this VPC.
    Service(&'a InstanceSnapshot),
}

// The current render's membership admits preparation. A later render derives
// membership again before attachment, including a fresh Instance snapshot.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Membership {
    Admin,
    Tenant,
    Service,
}

impl LoopbackInterface<'_> {
    fn membership(&self) -> Membership {
        match self {
            Self::Admin { .. } => Membership::Admin,
            Self::Tenant { .. } => Membership::Tenant,
            Self::Service(_) => Membership::Service,
        }
    }
}

struct MissingLoopback<'api> {
    vpc: VpcId,
    pool: ResourcePoolWithBackend<'api, IpAddr>,
    membership: Membership,
}

/// Cache each visited pair and prepare the lowest missing VPC outside SQL.
/// Later passes reload the interfaces and commit one needed pair at a time.
/// A later GET can use all committed progress.
pub(crate) struct RenderLoopbacks<'api> {
    api: &'api Api,
    dpu: DpuMachineId,
    enabled: bool,
    addresses: HashMap<VpcId, Option<IpAddr>>,
    next: Option<MissingLoopback<'api>>,
    prepared: Option<(VpcId, Allocation<'api, IpAddr>)>,
    attach: Option<Membership>,
    unusable_admin: bool,
    lifetime: Option<MachineCreationIdentity>,
}

impl<'api> RenderLoopbacks<'api> {
    /// Create an empty request cache. Stored addresses are read lazily; disabled loopbacks need no lookup.
    pub(crate) fn new(api: &'api Api, dpu: DpuMachineId, enabled: bool) -> Self {
        Self {
            api,
            dpu,
            enabled,
            addresses: HashMap::new(),
            next: None,
            prepared: None,
            attach: None,
            unusable_admin: false,
            lifetime: None,
        }
    }

    /// Whether this request has begun preparing provider work and needs bounded reloads.
    pub(crate) fn has_provider_work(&self) -> bool {
        self.lifetime.is_some()
    }

    /// Read the pair or allocate it in this transaction for Integrated. A missing
    /// provider pair stays out of the response until we can attach its exact grant.
    pub(crate) async fn address(
        &mut self,
        txn: &mut db::Transaction<'_>,
        vpc: VpcId,
        interface: LoopbackInterface<'_>,
    ) -> Result<Option<IpAddr>, tonic::Status> {
        if !self.enabled {
            return Ok(None);
        }
        if let Some(address) = self.addresses.get(&vpc) {
            // One interface on this DPU is enough to attach a prepared address.
            // Other interfaces in the same VPC share it.
            return Ok(*address);
        }
        let ip = if let Some(existing) =
            db::vpc_dpu_loopback::find(&mut *txn, &self.dpu, &vpc).await?
        {
            Some(existing.loopback_ip)
        } else {
            let pool = &self.api.common_pools.ethernet.pool_vpc_dpu_loopback_ip;
            let selected = self
                .api
                .resource_pool_registry
                .select_for_allocation(txn, pool)
                .await
                .map_err(|error| self.allocation_error(error))?;
            if !selected.uses_provider() {
                if let LoopbackInterface::Service(instance) = interface {
                    db::vpc_dpu_loopback::lock_rendered_instance(txn, instance).await?;
                }
                let ip = selected
                    .allocate_in_transaction(txn, OwnerType::Machine, &self.dpu.to_string(), None)
                    .await
                    .map_err(|error| self.allocation_error(error))?;
                db::vpc_dpu_loopback::persist(VpcDpuLoopback::new(self.dpu, vpc, ip), txn).await?;
                Some(ip)
            } else if let Some((_, prepared)) = self.prepared.as_ref().filter(|(id, _)| *id == vpc)
            {
                let value = prepared.value().copied();
                if matches!(interface, LoopbackInterface::Admin { ipv6: false })
                    && value.is_some_and(|value| value.is_ipv6())
                {
                    // A tenant or service port sharing this VPC may still use the
                    // value. Leave it uncached until every interface has rendered.
                    self.unusable_admin = true;
                    return Ok(None);
                }
                self.attach = Some(interface.membership());
                match interface {
                    LoopbackInterface::Tenant {
                        instance,
                        host,
                        uses_device_locator,
                    } => {
                        db::vpc_dpu_loopback::lock_rendered_instance(txn, instance).await?;
                        if uses_device_locator {
                            db::vpc_dpu_loopback::lock_rendered_host_topology(txn, host, self.dpu)
                                .await?;
                        }
                    }
                    LoopbackInterface::Service(instance) => {
                        db::vpc_dpu_loopback::lock_rendered_instance(txn, instance).await?;
                    }
                    LoopbackInterface::Admin { .. } => {}
                }
                value
            } else {
                // Polls rendering the same inputs pick the same next slot. Shared
                // admission rejects a second outstanding request for that slot.
                if self.next.as_ref().is_none_or(|next| vpc < next.vpc) {
                    self.next = Some(MissingLoopback {
                        vpc,
                        pool: selected,
                        membership: interface.membership(),
                    });
                }
                None
            }
        };
        self.addresses.insert(vpc, ip);
        Ok(ip)
    }

    /// Fence host interfaces and the machine group before a fresh render.
    /// This follows provider I/O or the first force-delete pass before dispatch.
    pub(crate) async fn lock_for_reload(
        &self,
        txn: &mut db::Transaction<'_>,
    ) -> CarbideResult<Option<HostMachineId>> {
        if self.lifetime.is_none() {
            return Ok(None);
        }
        match db::vpc_dpu_loopback::lock_host_for_render(txn, self.dpu).await {
            Ok(host) => Ok(Some(host)),
            Err(error @ db::DatabaseError::FailedPrecondition(_)) => {
                self.ensure_dpu_exists(txn).await?;
                Err(error.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Check the lifetime and deletion state immediately before attaching or preparing.
    /// Force deletion can still require the Admin generation from this exact DPU.
    /// Returns true when the caller must commit and render again, preparing the next pair if present.
    pub(crate) async fn finish_pass(
        &mut self,
        txn: &mut db::Transaction<'_>,
        snapshot: &ManagedHostStateSnapshot,
        dpu: &DpuMachine,
    ) -> CarbideResult<bool> {
        if self.next.is_none() && self.prepared.is_none() {
            return Ok(false);
        }
        if self.unusable_admin && self.attach.is_none() {
            return Err(CarbideError::FailedPrecondition(format!(
                "DPU {} cannot use the provider's IPv6 loopback without a complete admin IPv6 configuration",
                self.dpu
            )));
        }
        let first = self.lifetime.is_none();
        if first {
            self.lock_machine(txn).await?;
        }
        let current = MachineCreationIdentity::capture(&mut *txn, &self.dpu.into()).await?;
        if current.created().is_none()
            || self
                .lifetime
                .is_some_and(|old| old.created() != current.created())
        {
            return Err(CarbideError::FailedPrecondition(format!(
                "DPU {} lifetime changed during loopback preparation",
                self.dpu
            )));
        }
        self.lifetime = Some(current);

        let host_is_deleting = matches!(
            snapshot.host_snapshot.state.value,
            ManagedHostState::ForceDeletion
        );
        if (current.is_force_deleting() || host_is_deleting)
            && (self.attach.is_some() || self.next.is_some())
        {
            // The initial render only took the machine locks after reading the
            // configuration. Reload under those locks before using the Admin exception.
            if first {
                self.next.take();
                self.addresses.clear();
                return Ok(true);
            }
            let next = self.next.as_ref().map(|pair| pair.membership);
            let awaiting_admin = current.is_force_deleting()
                && host_is_deleting
                && snapshot.use_admin_network()
                && self.attach != Some(Membership::Tenant)
                && next != Some(Membership::Tenant)
                && !dpu.managed_host_network_config_version_synced(
                    snapshot.host_snapshot.network_config.version,
                )
                && snapshot.host_snapshot.force_delete_requires_admin_ack == Some(true);
            if !awaiting_admin {
                return Err(CarbideError::FailedPrecondition(format!(
                    "DPU {} is being force deleted",
                    self.dpu
                )));
            }
            // Orphan consent can leave a live service port on a secondary DPU
            // while it applies Admin. Fence that same membership before dispatch
            // as well as at attachment. Force cleanup releases both kinds of pair.
            if next == Some(Membership::Service) {
                let instance = snapshot
                    .instance
                    .as_ref()
                    .filter(|i| i.deleted.is_none())
                    .ok_or_else(|| {
                        CarbideError::FailedPrecondition(format!(
                            "DPU {} lost its service instance during loopback preparation",
                            self.dpu
                        ))
                    })?;
                db::vpc_dpu_loopback::lock_rendered_instance(txn, instance).await?;
            }
        }
        if self.attach.is_some()
            && let Some((vpc, prepared)) = &self.prepared
        {
            let ip = prepared.allocate(txn).await?;
            db::vpc_dpu_loopback::persist(VpcDpuLoopback::new(self.dpu, *vpc, ip), txn).await?;
        }
        Ok(self.next.is_some())
    }

    /// An acknowledged commit makes the association and receipt visible together.
    /// A prepared pair that disappeared from the render still needs cancellation.
    pub(crate) fn committed(&mut self) {
        if self.attach.take().is_some() {
            self.prepared.take();
        }
        self.unusable_admin = false;
    }

    /// Prepare one missing pair. On shutdown or timeout, give the allocator time
    /// to save the cancellation before returning the error.
    pub(crate) async fn prepare(&mut self, deadline: Instant) -> CarbideResult<()> {
        let Some(MissingLoopback { vpc, pool, .. }) = self.next.take() else {
            return Ok(());
        };
        self.addresses.clear();
        let owner = self.dpu.to_string();
        let slot = VpcDpuLoopback::allocation_slot(&vpc);
        let cancel = self.api.cancel_token.child_token();
        let request = pool.prepare_allocation(
            &self.api.database_connection,
            OwnerType::Machine,
            &owner,
            &slot,
            None,
            &cancel,
        );
        tokio::pin!(request);
        let interruption = tokio::select! {
            biased;
            _ = self.api.cancel_token.cancelled() => CarbideError::ResourcePoolCancelled {
                operation: "DPU network configuration",
            },
            _ = tokio::time::sleep_until(deadline) => Self::timeout(),
            result = &mut request => {
                self.prepared = Some((vpc, result?));
                return Ok(());
            }
        };
        cancel.cancel();
        // A provider can still return a grant after cancellation. Keep it so the
        // caller can cancel that exact allocation before returning the original error.
        if let Ok(allocation) = request.await {
            self.prepared = Some((vpc, allocation));
        }
        Err(interruption)
    }

    /// Cancel the exact unused attempt. A lost COMMIT response is safe because
    /// the allocator leaves an attached receipt intact.
    pub(crate) async fn cancel_unused(&mut self) {
        if let Some((vpc_id, allocation)) = self.prepared.take()
            && let Err(error) = allocation.cancel(&self.api.database_connection).await
        {
            tracing::warn!(dpu_machine_id = %self.dpu, %vpc_id, %error, "could not cancel unused VPC loopback");
        }
    }

    /// The next poll can use any pairs committed before this request ran out of time.
    pub(crate) fn timeout() -> CarbideError {
        CarbideError::ResourcePoolDeadlineExceeded {
            operation: "DPU network configuration",
        }
    }

    /// Skip a busy group so a network writer holding another row can finish.
    async fn lock_machine(&self, txn: &mut db::Transaction<'_>) -> CarbideResult<()> {
        if !db::machine::try_lock_group_for_update(txn, &self.dpu.into()).await? {
            self.ensure_dpu_exists(txn).await?;
            return Err(CarbideError::FailedPrecondition(format!(
                "DPU {} machine group is busy or changed; retry network configuration",
                self.dpu
            )));
        }
        Ok(())
    }

    /// A failed lock can mean the group changed or is busy. Callers need to
    /// distinguish those retryable conflicts from deletion of the requested DPU.
    async fn ensure_dpu_exists(&self, txn: &mut db::Transaction<'_>) -> CarbideResult<()> {
        db::machine::find_dpu_id(&mut *txn, &self.dpu)
            .await?
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "machine",
                id: self.dpu.to_string(),
            })?;
        Ok(())
    }

    /// Preserve the native allocator's diagnostic and counter on the existing RPC.
    fn allocation_error(&self, error: ResourcePoolBackendError) -> tonic::Status {
        let error = match error {
            ResourcePoolBackendError::Integrated(error) => error,
            ResourcePoolBackendError::Registry(ResourcePoolRegistryError::Database(error)) => {
                error.into()
            }
            other => return CarbideError::from(other).into(),
        };
        db::vpc_dpu_loopback::allocation_error(
            &self.api.common_pools.ethernet.pool_vpc_dpu_loopback_ip,
            &self.dpu.to_string(),
            &self.api.instrumentation,
            error,
        )
        .into()
    }
}
