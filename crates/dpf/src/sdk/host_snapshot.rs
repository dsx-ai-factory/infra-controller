// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use serde::Serialize;
use serde_json::{Value, json};

use super::{DPU_OWNED_BY_DEPLOYMENT_LABEL, DpfSdk, dpu_cr_name, node_id_from_dpu_node_cr_name};
use crate::error::DpfError;
use crate::repository::{
    BfbRepository, BlueFieldSoftwareRepository, DpuDeploymentRepository, DpuDeviceRepository,
    DpuFlavorRepository, DpuNodeRepository, DpuRepository, DpuServiceRepository,
};

impl<R, L> DpfSdk<R, L>
where
    R: DpuNodeRepository
        + DpuDeviceRepository
        + DpuRepository
        + DpuDeploymentRepository
        + BfbRepository
        + BlueFieldSoftwareRepository
        + DpuFlavorRepository
        + DpuServiceRepository,
{
    /// Adds an incident overview to the existing host snapshot without expanding lifecycle reads.
    /// Related software describes deployment intent, falling back to the DPU's current references.
    pub async fn snapshot_host_overview(&self, node_name: &str) -> Result<Value, DpfError> {
        let resources = self.read_host_snapshot(node_name).await?;
        let mut payload = serde_json::to_value(&resources.summary)?;
        let mut overview = Vec::new();
        let mut missing_dpus = Vec::new();
        for device_ref in resources
            .node
            .as_ref()
            .and_then(|node| node.spec.dpus.as_ref())
            .into_iter()
            .flatten()
        {
            let name = dpu_cr_name(
                device_ref
                    .name
                    .strip_prefix("device-")
                    .unwrap_or(&device_ref.name),
                node_id_from_dpu_node_cr_name(node_name),
            );
            if !resources
                .dpus
                .iter()
                .any(|dpu| dpu.metadata.name.as_deref() == Some(&name))
            {
                missing_dpus.push(name);
            }
        }
        for dpu in &resources.dpus {
            let device = match resources.devices.get(&dpu.spec.dpu_device_name) {
                Some(device) => Some(device.clone()),
                None => {
                    DpuDeviceRepository::get(
                        &*self.repo,
                        &dpu.spec.dpu_device_name,
                        &self.namespace,
                    )
                    .await?
                }
            };
            let node = if dpu.spec.dpu_node_name == node_name {
                resources.node.clone()
            } else {
                DpuNodeRepository::get(&*self.repo, &dpu.spec.dpu_node_name, &self.namespace)
                    .await?
            };
            let owner = dpu
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(DPU_OWNED_BY_DEPLOYMENT_LABEL));
            let deployment_name =
                owner.and_then(|value| value.strip_prefix(&format!("{}_", self.namespace)));
            let deployment = if let Some(name) = deployment_name {
                DpuDeploymentRepository::get(&*self.repo, name, &self.namespace).await?
            } else {
                None
            };
            let mut deployment =
                resource(deployment.as_ref(), &["dpus"], &["phase", "conditions"])?;
            if !deployment.is_null() {
                deployment["spec"]["dpus"] = fields(
                    &deployment["spec"]["dpus"],
                    &["bfb", "blueFieldSoftware", "flavor"],
                );
            }
            let dpu = resource(
                Some(dpu),
                &[
                    "dpuDeviceName",
                    "dpuNodeName",
                    "dpuFlavor",
                    "bfb",
                    "blueFieldSoftware",
                    "bmcIP",
                ],
                &[
                    "phase",
                    "observedGeneration",
                    "agentLastStartupTime",
                    "identityMode",
                    "outdated",
                    "dpuReconfig",
                    "conditions",
                    "operationalConditions",
                    "agentStatus",
                ],
            )?;
            let reference = |desired: &str, current: &str| {
                deployment["spec"]["dpus"][desired]
                    .as_str()
                    .or_else(|| dpu["spec"][current].as_str())
            };
            let bfb = if let Some(name) = reference("bfb", "bfb") {
                BfbRepository::get(&*self.repo, name, &self.namespace).await?
            } else {
                None
            };
            let software = if let Some(name) = reference("blueFieldSoftware", "blueFieldSoftware") {
                BlueFieldSoftwareRepository::get(&*self.repo, name, &self.namespace).await?
            } else {
                None
            };
            let flavor = if let Some(name) = reference("flavor", "dpuFlavor") {
                DpuFlavorRepository::get(&*self.repo, name, &self.namespace).await?
            } else {
                None
            };
            let services = if let Some(owner) = owner {
                let mut names = DpuServiceRepository::list_by_selector(
                    &*self.repo,
                    &self.namespace,
                    &format!("{DPU_OWNED_BY_DEPLOYMENT_LABEL}={owner}"),
                )
                .await?
                .into_iter()
                .filter_map(|service| service.metadata.name)
                .collect::<Vec<_>>();
                names.sort();
                Some(names)
            } else {
                None
            };
            overview.push(json!({
                "dpu": dpu,
                "dpu_device": resource(device.as_ref(), &["bmcIp", "bmcPort", "serialNumber"], &["bmcIp", "bmcPort", "conditions"])?,
                "dpu_node": resource(node.as_ref(), &["dpus"], &["kubeNodeRef", "conditions"])?,
                "deployment": deployment,
                "bfb": resource(bfb.as_ref(), &["url"], &["phase", "conditions"])?,
                "bluefield_software": resource(software.as_ref(), &["osIso"], &["phase", "conditions"])?,
                "flavor": resource(flavor.as_ref(), &["dpuType"], &["phase", "conditions"])?,
                "services": services,
            }));
        }
        payload["namespace"] = json!(self.namespace);
        payload["overview"] = json!(overview);
        payload["missing_dpus"] = json!(missing_dpus);
        Ok(payload)
    }
}

/// Keep diagnostic fields while excluding credentials and unrelated resource configuration.
fn resource<T: Serialize>(
    value: Option<&T>,
    spec: &[&str],
    status: &[&str],
) -> Result<Value, DpfError> {
    let Some(value) = value else {
        return Ok(Value::Null);
    };
    let value = serde_json::to_value(value)?;
    Ok(json!({
        "metadata": fields(&value["metadata"], &["name", "labels", "annotations"]),
        "spec": fields(&value["spec"], spec),
        "status": fields(&value["status"], status),
    }))
}

fn fields(value: &Value, names: &[&str]) -> Value {
    Value::Object(
        names
            .iter()
            .filter_map(|name| {
                value
                    .get(*name)
                    .filter(|value| !value.is_null())
                    .map(|value| ((*name).to_owned(), value.clone()))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests;
