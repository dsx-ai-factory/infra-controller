// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Passive comparisons against caller-selected manifests, without creating RMS jobs.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::time::Duration;

use carbide_instrument::red;
use carbide_rack::firmware_update::{build_new_node_info, firmware_type_for_profile};
use carbide_rack::rms_node_type::{
    compute_node_identity_for_profile, firmware_object_component_filters_for_node_identities,
    power_shelf_node_identity_for_profile, switch_node_identity_for_profile,
};
use librms::RackManagerError;
use librms::protos::rack_manager as rms;
use tokio::time::{Instant, timeout_at};

use super::RmsRackFirmwareUpdateManager;
use crate::error::ComponentManagerError;
use crate::{
    DeviceFirmwareExpectations, FirmwareComparisonInventory, FirmwareExpectation,
    FirmwareExpectationError, FirmwareExpectationStatus, RackFirmwareExpectationsRequest,
};

// Keep one comparison RPC active per call and cap the entire diagnostic read
// at 30 seconds, including SDK connection setup and retries. Batches never mix
// roles, so 256 slots can require six calls. QA must assess full-rack latency;
// this ceiling bounds caller work without promising every device completes.
const MAX_ENDPOINTS: usize = 256;
const BATCH_SIZE: usize = 64;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
// Bound manifest copies independently of a deployment's transport limits.
const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILTERS: usize = 256;
const MAX_DESCRIPTOR_ATTRIBUTES: usize = 256;
const MAX_ROWS: usize = 256;
// Permit extra malformed evidence without rejecting a full 64-node reply for
// one duplicate. Beyond this cap, reject the batch before repeated node scans.
// This bounds post-decode work, not allocations made by the SDK decoder.
const MAX_RESPONSE_ENTRIES: usize = 256;
const MAX_FIELD_BYTES: usize = 1024;
const MAX_METADATA_BYTES: usize = 64 * 1024;

/// One distinct caller identity and every result slot that requested it.
struct NodeRead {
    node: Option<rms::NodeInfo>,
    role: usize,
    slots: Vec<usize>,
    conflicting: bool,
}

impl RmsRackFirmwareUpdateManager {
    /// Keeps descriptor preparation, role batches and projection within one deadline.
    pub(super) async fn read_firmware_expectations(
        &self,
        request: RackFirmwareExpectationsRequest<'_>,
    ) -> Result<Vec<DeviceFirmwareExpectations>, ComponentManagerError> {
        let local_deadline = Instant::now() + READ_TIMEOUT;
        let deadline = request
            .inventory_associations_deadline
            .map_or(local_deadline, |caller| caller.min(local_deadline));
        validate_request(&request)?;
        let roles = [
            (
                "compute",
                request.machines,
                compute_node_identity_for_profile(request.profile),
            ),
            (
                "switch",
                request.switches,
                switch_node_identity_for_profile(request.profile),
            ),
            (
                "power_shelf",
                request.power_shelves,
                power_shelf_node_identity_for_profile(request.profile),
            ),
        ];
        let mut results = Vec::new();
        let mut nodes = BTreeMap::<&str, NodeRead>::new();
        // Resolve every descriptor before dispatch: a conflicting repeat in a
        // later batch must be found before sending credentials for that ID.
        for (role, (role_name, devices, identity)) in roles.iter().enumerate() {
            if !devices.is_empty() && identity.is_err() {
                tracing::debug!(
                    category = "profile",
                    role = *role_name,
                    "RMS firmware comparison profile identity unavailable"
                );
            }
            for device in *devices {
                let slot = results.len();
                results.push(DeviceFirmwareExpectations {
                    node_id: device.node_id.clone(),
                    expectations: Err(FirmwareExpectationError::DeadlineExceeded),
                });
                let node = identity
                    .as_ref()
                    .ok()
                    .map(|identity| build_new_node_info(request.rack_id, device, identity));
                match nodes.entry(&device.node_id) {
                    Entry::Vacant(entry) => {
                        entry.insert(NodeRead {
                            node,
                            role,
                            slots: vec![slot],
                            conflicting: false,
                        });
                    }
                    Entry::Occupied(mut entry) => {
                        let read = entry.get_mut();
                        read.conflicting |= read.role != role || read.node != node;
                        read.slots.push(slot);
                    }
                }
            }
        }
        for read in nodes
            .values()
            .filter(|read| read.conflicting || read.node.is_none())
        {
            if read.conflicting {
                tracing::debug!(
                    category = "descriptor_conflict",
                    "RMS firmware comparison request descriptors conflict"
                );
            }
            for slot in &read.slots {
                results[*slot].expectations = Err(FirmwareExpectationError::ReadFailed);
            }
        }

        // A role-specific descriptor/filter rejection must not prevent another
        // role from returning evidence. Each reply identifies nodes by ID only.
        for (role, (role_name, _, identity)) in roles.iter().enumerate() {
            let Ok(identity) = identity else { continue };
            let (component_filters, node_descriptor_component_filters) =
                firmware_object_component_filters_for_node_identities(
                    request.components,
                    [identity],
                );
            let reads: Vec<_> = nodes
                .values()
                .filter_map(|read| {
                    if read.role != role || read.conflicting {
                        return None;
                    }
                    read.node.as_ref().map(|node| (read, node))
                })
                .collect();
            for batch in reads.chunks(BATCH_SIZE) {
                // Skipped batches have no outbound observation. Completed
                // peers keep their evidence when a later batch times out.
                if Instant::now() >= deadline {
                    tracing::debug!(
                        category = "unattempted_deadline",
                        role = *role_name,
                        "RMS firmware comparison batch skipped after deadline"
                    );
                    return Ok(results);
                }
                let command = rms::CompareFirmwareObjectRequest {
                    config_json: request.config_json.to_owned(),
                    firmware_type: firmware_type_for_profile(request.profile).to_owned(),
                    nodes: Some(rms::NodeSet {
                        nodes: batch
                            .iter()
                            .map(|(_, node)| rms::NodeInfo::clone(node))
                            .collect(),
                    }),
                    component_filters: component_filters.clone(),
                    node_descriptor_component_filters: node_descriptor_component_filters.clone(),
                    object_id: String::new(),
                    inventory_components: Vec::new(),
                };
                if Instant::now() >= deadline {
                    return Ok(results);
                }
                let attempt = async {
                    // RED logs errors, so strip SDK diagnostic text before it
                    // can see an echoed credential, manifest or response body.
                    let rpc = async {
                        self.client
                            .compare_firmware_object(command)
                            .await
                            .map_err(|error| match error {
                                RackManagerError::ApiInvocationError(status) => {
                                    tracing::debug!(category = "rpc", grpc_status_code = ?status.code(),
                                        role = *role_name, node_count = batch.len(),
                                        "RMS firmware comparison RPC failed");
                                    if status.code() == tonic::Code::Unimplemented {
                                        FirmwareExpectationError::Unsupported
                                    } else {
                                        FirmwareExpectationError::ReadFailed
                                    }
                                }
                                RackManagerError::TlsError(_) => {
                                    tracing::debug!(category = "tls", role = *role_name,
                                        node_count = batch.len(), "RMS firmware comparison TLS failed");
                                    FirmwareExpectationError::ReadFailed
                                }
                            })
                    };
                    let response = timeout_at(deadline, rpc).await;
                    // Tokio polls a ready future before its timer. Evidence
                    // completed at the deadline is unavailable even if ready.
                    if Instant::now() >= deadline {
                        tracing::debug!(
                            category = "rpc_deadline",
                            role = *role_name,
                            "RMS firmware comparison RPC exceeded the shared deadline"
                        );
                        return Err(FirmwareExpectationError::DeadlineExceeded);
                    }
                    response.unwrap_or(Err(FirmwareExpectationError::DeadlineExceeded))
                };
                let response = red::instrumented(
                    &self.instrumentation,
                    "rms",
                    "compare_firmware_object",
                    attempt,
                )
                .await;
                // Project every on-time manifest in this reply before scanning
                // optional names. One node's name scan must not cost another
                // node its already available manifest.
                let mut manifests = Vec::with_capacity(batch.len());
                for (read, node) in batch {
                    if Instant::now() >= deadline {
                        break;
                    }
                    let manifest = match &response {
                        Ok(response) => manifest_for_node(response, &node.node_id),
                        Err(error) => Err(*error),
                    };
                    if Instant::now() >= deadline {
                        break;
                    }
                    manifests.push((read, manifest));
                }
                let include_associations = request.inventory_associations_deadline.is_some();
                if include_associations && !manifests.is_empty() && Instant::now() < deadline {
                    // Let the caller collect its other ready readers before
                    // spending the rest of its budget on installed names.
                    tokio::task::yield_now().await;
                }
                for (read, manifest) in manifests {
                    let expectations = manifest
                        .map(|manifest| manifest.into_expectations(include_associations, deadline));
                    for slot in &read.slots {
                        results[*slot].expectations = expectations.clone();
                    }
                }
            }
        }
        Ok(results)
    }
}

/// Admits counts, text sizes and node IDs before descriptor or manifest copies.
fn validate_request(
    request: &RackFirmwareExpectationsRequest<'_>,
) -> Result<(), ComponentManagerError> {
    let invalid = |field| {
        ComponentManagerError::InvalidArgument(format!(
            "firmware comparison request {field} violates application limits"
        ))
    };
    let count = request
        .machines
        .len()
        .saturating_add(request.switches.len())
        .saturating_add(request.power_shelves.len());
    if count > MAX_ENDPOINTS {
        return Err(invalid("endpoint count"));
    }
    if request.config_json.len() > MAX_MANIFEST_BYTES {
        return Err(invalid("manifest size"));
    }
    if request.rack_id.as_str().len() > MAX_FIELD_BYTES {
        return Err(invalid("rack ID size"));
    }
    if request.components.len() > MAX_FILTERS {
        return Err(invalid("filter count"));
    }
    let mut filter_bytes = 0;
    for component in request.components {
        filter_bytes += component.len();
        if component.len() > MAX_FIELD_BYTES || filter_bytes > MAX_METADATA_BYTES {
            return Err(invalid("filter text size"));
        }
    }
    let profile = request.profile;
    let capabilities = &profile.rack_capabilities;
    // Size violations reject the whole input before preparation. Missing role
    // identity is different: it adds no work and only makes that role unavailable.
    let mut attribute_bytes = 0;
    for attributes in [
        &profile.attributes,
        &capabilities.compute.attributes,
        &capabilities.switch.attributes,
        &capabilities.power_shelf.attributes,
    ] {
        if attributes.len() > MAX_DESCRIPTOR_ATTRIBUTES {
            return Err(invalid("descriptor attribute count"));
        }
        for (key, value) in attributes {
            if key.len() > MAX_FIELD_BYTES || value.len() > MAX_FIELD_BYTES {
                return Err(invalid("descriptor attribute field size"));
            }
            attribute_bytes += key.len() + value.len();
            if attribute_bytes > MAX_METADATA_BYTES {
                return Err(invalid("descriptor attribute text size"));
            }
        }
    }
    for vendor in [
        &capabilities.compute.vendor,
        &capabilities.switch.vendor,
        &capabilities.power_shelf.vendor,
    ]
    .into_iter()
    .flatten()
    {
        if vendor.len() > MAX_FIELD_BYTES {
            return Err(invalid("vendor size"));
        }
    }
    if profile
        .product_family
        .as_ref()
        .is_some_and(|family| family.as_str().len() > MAX_FIELD_BYTES)
    {
        return Err(invalid("product family size"));
    }
    for device in request
        .machines
        .iter()
        .chain(request.switches)
        .chain(request.power_shelves)
    {
        let fields = [
            device.node_id.as_str(),
            device.mac.as_str(),
            device.bmc_ip.as_str(),
            device.bmc_username.as_str(),
            device.bmc_password.as_str(),
            device.os_mac.as_deref().unwrap_or_default(),
            device.os_ip.as_deref().unwrap_or_default(),
            device.os_username.as_deref().unwrap_or_default(),
            device.os_password.as_deref().unwrap_or_default(),
            device.os_hostname.as_deref().unwrap_or_default(),
        ];
        if device.node_id.is_empty() {
            return Err(invalid("empty node ID"));
        }
        if fields.iter().any(|field| field.len() > MAX_FIELD_BYTES) {
            return Err(invalid("endpoint field size"));
        }
    }
    Ok(())
}

/// Rows validated for one node plus the RMS fields needed only when a caller
/// requests evidence about which installed version was compared.
struct NodeManifest<'a> {
    expectations: Vec<FirmwareExpectation>,
    comparisons: &'a [rms::FirmwareManifestComponentComparison],
    remaining_bytes: usize,
}

/// Requires unique `nodes` evidence and successful `node_results` evidence.
/// An aggregate failure can describe another node and cannot erase this one.
fn manifest_for_node<'a>(
    response: &'a rms::CompareFirmwareObjectResponse,
    node_id: &str,
) -> Result<NodeManifest<'a>, FirmwareExpectationError> {
    use FirmwareExpectationError::{LimitExceeded, ReadFailed};

    let reject = |reason: &'static str| {
        tracing::debug!(
            category = "response",
            reason,
            "RMS firmware comparison evidence rejected"
        );
        ReadFailed
    };
    let limit = |reason: &'static str| {
        tracing::debug!(
            category = "response_limit",
            reason,
            "RMS firmware comparison limit exceeded"
        );
        LimitExceeded
    };
    let batch = response
        .response
        .as_ref()
        .ok_or_else(|| reject("missing_envelope"))?;
    if response.nodes.len() > MAX_RESPONSE_ENTRIES
        || batch.node_results.len() > MAX_RESPONSE_ENTRIES
    {
        return Err(limit("batch_records"));
    }
    let mut matches = response.nodes.iter().filter(|node| node.node_id == node_id);
    let node = matches.next().ok_or_else(|| reject("missing_comparison"))?;
    if matches.next().is_some() {
        return Err(reject("duplicate_comparison"));
    }
    let mut operations = batch
        .node_results
        .iter()
        .filter(|node| node.node_id == node_id);
    // The RMS comparison handler emits a result for each requested node. Unlike
    // inventory payloads alone, a comparison needs that explicit success evidence.
    let operation = operations
        .next()
        .ok_or_else(|| reject("missing_operation"))?;
    if operations.next().is_some() {
        return Err(reject("duplicate_operation"));
    }
    if operation.status != rms::ReturnCode::Success as i32 || !operation.error_message.is_empty() {
        return Err(reject("failed_operation"));
    }
    if node.components.len() > MAX_ROWS {
        return Err(limit("row_count"));
    }
    let mut retained_bytes = 0;
    let mut rows = Vec::with_capacity(node.components.len());
    for row in &node.components {
        // The comparison reason is RMS diagnostic text. Only manifest metadata
        // and, when the comparison identifies it, the installed pair are retained.
        let fields = [
            &row.component,
            &row.proposed_version,
            &row.sku_id,
            &row.target,
        ];
        if fields.iter().any(|field| field.len() > MAX_FIELD_BYTES) {
            return Err(limit("field_bytes"));
        }
        retained_bytes += fields.iter().map(|field| field.len()).sum::<usize>();
        if retained_bytes > MAX_METADATA_BYTES {
            return Err(limit("metadata_bytes"));
        }
        let present = |field: &String| (!field.is_empty()).then(|| field.clone());
        rows.push(FirmwareExpectation {
            component: present(&row.component),
            proposed_version: present(&row.proposed_version),
            sku_id: present(&row.sku_id),
            reported_target: present(&row.target),
            status: match rms::FirmwareComparisonStatus::try_from(row.status) {
                Ok(rms::FirmwareComparisonStatus::Unspecified) => {
                    FirmwareExpectationStatus::Unspecified
                }
                Ok(rms::FirmwareComparisonStatus::Matched) => FirmwareExpectationStatus::Matched,
                Ok(rms::FirmwareComparisonStatus::Mismatched) => {
                    FirmwareExpectationStatus::Mismatched
                }
                Ok(rms::FirmwareComparisonStatus::Missing) => FirmwareExpectationStatus::Missing,
                Ok(rms::FirmwareComparisonStatus::Unverified) => {
                    FirmwareExpectationStatus::Unverified
                }
                Err(_) => FirmwareExpectationStatus::Unknown(row.status),
            },
            installed: None,
        });
    }
    Ok(NodeManifest {
        expectations: rows,
        comparisons: &node.components,
        remaining_bytes: MAX_METADATA_BYTES - retained_bytes,
    })
}

impl NodeManifest<'_> {
    /// Inspect every name before linking any row, so a partial scan cannot
    /// establish uniqueness. Ordinary reads return the manifest immediately.
    fn into_expectations(
        mut self,
        include_inventory_associations: bool,
        deadline: Instant,
    ) -> Vec<FirmwareExpectation> {
        if !include_inventory_associations || Instant::now() >= deadline {
            return self.expectations;
        }
        let Some(name_counts) =
            comparison_name_counts(self.comparisons, &mut self.remaining_bytes, deadline)
        else {
            return self.expectations;
        };
        for (expectation, row) in self.expectations.iter_mut().zip(self.comparisons) {
            if Instant::now() >= deadline {
                break;
            }
            if name_counts.get(row.installed_component.trim()) != Some(&1) {
                continue;
            }
            if let Some(installed) =
                installed_comparison(row, expectation.status, self.remaining_bytes)
            {
                self.remaining_bytes -= installed.version.len();
                expectation.installed = Some(installed);
            }
        }
        self.expectations
    }
}

/// Count individual names across every row, including those in comma-delimited
/// lists. RMS has emitted both per-instance rows and lists of distinct inventory
/// names joined with ", ". Ignore padding when checking for conflicting claims.
fn comparison_name_counts<'a>(
    comparisons: &'a [rms::FirmwareManifestComponentComparison],
    remaining_bytes: &mut usize,
    deadline: Instant,
) -> Option<BTreeMap<&'a str, usize>> {
    let mut counts = BTreeMap::new();
    for row in comparisons {
        let name = &row.installed_component;
        if Instant::now() >= deadline || name.len() > MAX_FIELD_BYTES {
            return None;
        }
        if name.split(',').all(|part| part.trim().is_empty()) {
            // A live comparison with a version but no name could refer to
            // any of the other installed components on this device.
            if matches!(
                rms::FirmwareComparisonStatus::try_from(row.status),
                Ok(rms::FirmwareComparisonStatus::Matched
                    | rms::FirmwareComparisonStatus::Mismatched)
            ) && (row.installed_version.len() > MAX_FIELD_BYTES
                || !row.installed_version.trim().is_empty())
            {
                return None;
            }
            continue;
        }
        *remaining_bytes = remaining_bytes.checked_sub(name.len())?;
        // Only names reported individually can receive an association. This
        // bounds the map to one key per row even for lists of many short names.
        if !name.contains(',') {
            counts.insert(name.trim(), 0);
        }
    }
    for row in comparisons {
        if Instant::now() >= deadline {
            return None;
        }
        for name in row.installed_component.split(',') {
            if let Some(count) = counts.get_mut(name.trim()) {
                *count += 1;
            }
        }
    }
    Some(counts)
}

/// The installed name is unique by this point. An unreadable or grouped
/// version affects only this row, so leave room for other installed versions.
fn installed_comparison(
    row: &rms::FirmwareManifestComponentComparison,
    status: FirmwareExpectationStatus,
    remaining_bytes: usize,
) -> Option<FirmwareComparisonInventory> {
    let version = &row.installed_version;
    if version.len() > remaining_bytes.min(MAX_FIELD_BYTES)
        || !matches!(
            status,
            FirmwareExpectationStatus::Matched | FirmwareExpectationStatus::Mismatched
        )
        || row.component.trim().is_empty()
        || row.proposed_version.trim().is_empty()
        || version.trim().is_empty()
        || version.contains(',')
    {
        return None;
    }
    // Preserve both strings so Core can check their exact spelling against
    // the independent inventory read.
    Some(FirmwareComparisonInventory {
        name: row.installed_component.clone(),
        version: version.clone(),
    })
}

#[cfg(test)]
mod tests;
