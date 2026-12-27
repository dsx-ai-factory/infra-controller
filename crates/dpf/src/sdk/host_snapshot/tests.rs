// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use http::{Request, Response};
use kube::Client;
use kube::client::Body;
use serde_json::{Value, json};
use tower_test::mock;

use crate::sdk::{DpfSdk, NoLabels};
use crate::{DPU_MACHINE_ID_LABEL, KubeRepository};

const NS: &str = "incident-test";
const PROVISIONING: &str = "/apis/provisioning.dpu.nvidia.com/v1alpha1/namespaces/incident-test";
const SERVICES: &str = "/apis/svc.dpu.nvidia.com/v1alpha1/namespaces/incident-test";

fn resource(kind: &str, name: &str, mut spec: Value, status: Value) -> Value {
    if kind == "DPUDeployment" {
        spec["dpus"]["dpuSetStrategy"] = json!({"type": "OnDelete"});
        spec["dpus"]["nodeEffect"] = json!({});
        spec["services"] = json!({});
        spec["serviceChains"] = json!({"switches": [], "upgradePolicy": {"applyNodeEffect": true}});
    }
    json!({"apiVersion": "provisioning.dpu.nvidia.com/v1alpha1", "kind": kind,
        "metadata": {"name": name, "namespace": NS}, "spec": spec, "status": status})
}

#[tokio::test]
async fn incident_reads_named_resources_and_owner_selected_services() {
    for mode in [
        "desired-bfb",
        "desired-software",
        "missing-deployment",
        "no-owner",
        "missing-dpu",
    ] {
        let (service, mut handle) = mock::pair::<Request<Body>, Response<Body>>();
        let sdk = DpfSdk {
            repo: Arc::new(KubeRepository::with_client(Client::new(service, NS))),
            namespace: NS.to_owned(),
            labeler: NoLabels,
            operator_version: semver::Version::new(30, 0, 0),
            shared_bmc_password_ready: Arc::new(AtomicBool::new(false)),
            _bmc_bootstrap_guard: None,
        };
        let node = resource(
            "DPUNode",
            "node-host",
            json!({"dpus": [{"name": "device-card"}]}),
            json!({"kubeNodeRef": "worker", "conditions": []}),
        );
        let mut device = resource(
            "DPUDevice",
            "device-card",
            json!({"serialNumber": "serial", "bmcIp": "192.0.2.1", "bmcPort": 443}),
            json!({"bmcIp": "192.0.2.2", "bmcPort": 444, "conditions": []}),
        );
        device["metadata"]["labels"] = json!({DPU_MACHINE_ID_LABEL: "machine-id"});
        let mut dpu = resource(
            "DPU",
            "node-host-device-card",
            json!({
                "dpuDeviceName": "device-card", "dpuNodeName": "node-host", "dpuFlavor": "current-flavor",
                "bfb": "current-bfb", "bmcIP": "192.0.2.3", "serialNumber": "serial", "nodeEffect": {"noEffect": true}
            }),
            json!({"phase": "Ready", "observedGeneration": 7,
                "dpuReconfig": {"inProgress": false, "round": 2, "completedRound": 1},
                "outdated": {"reason": "ConfigurationChanged", "timeStamp": "2026-12-16T00:00:00Z", "message": "old to desired"},
                "agentStatus": {"rebootMethod": "NoAction", "rebootSequenceCount": 0,
                    "lastObservedPendingNvconfig": {"bootID": "boot-id", "devices": [{"device": "0000:03:00.0", "entries": [{"name": "MSIX", "default": "2", "current": "0", "next_boot": "2"}]}]}}
            }),
        );
        if mode != "no-owner" {
            dpu["metadata"]["labels"] =
                json!({"svc.dpu.nvidia.com/owned-by-dpudeployment": "incident-test_deployment"});
        }
        let mut expected = vec![
            (format!("{PROVISIONING}/dpunodes/node-host"), Some(node)),
            (
                format!("{PROVISIONING}/dpudevices/device-card"),
                Some(device),
            ),
            (
                format!("{PROVISIONING}/dpus/node-host-device-card"),
                if mode == "missing-dpu" {
                    None
                } else {
                    Some(dpu)
                },
            ),
        ];
        let fallback = matches!(mode, "missing-deployment" | "no-owner");
        if mode != "missing-dpu" {
            if mode != "no-owner" {
                let software = if mode == "desired-software" {
                    json!({"blueFieldSoftware": "desired-software", "flavor": "desired-flavor"})
                } else {
                    json!({"bfb": "desired-bfb", "flavor": "desired-flavor"})
                };
                expected.push((
                    format!("{SERVICES}/dpudeployments/deployment"),
                    if mode == "missing-deployment" {
                        None
                    } else {
                        Some(resource(
                            "DPUDeployment",
                            "deployment",
                            json!({"dpus": software}),
                            json!({"conditions": []}),
                        ))
                    },
                ));
            }
            // Each absent desired field falls back independently, including BFB on a transition to software.
            let bfb_name = if fallback || mode == "desired-software" {
                "current-bfb"
            } else {
                "desired-bfb"
            };
            expected.push((
                format!("{PROVISIONING}/bfbs/{bfb_name}"),
                Some(resource(
                    "BFB",
                    bfb_name,
                    json!({"url": "https://example.com/image.bfb"}),
                    json!({"phase": "Ready", "conditions": []}),
                )),
            ));
            if mode == "desired-software" {
                expected.push((
                    format!("{PROVISIONING}/bluefieldsoftwares/desired-software"),
                    Some(resource(
                        "BlueFieldSoftware",
                        "desired-software",
                        json!({"osIso": "https://example.com/os.iso"}),
                        json!({"phase": "Ready", "conditions": []}),
                    )),
                ));
            }
            let flavor_name = if fallback {
                "current-flavor"
            } else {
                "desired-flavor"
            };
            expected.push((format!("{PROVISIONING}/dpuflavors/{flavor_name}"), None));
            if mode != "no-owner" {
                expected.push((format!("{SERVICES}/dpuservices"), Some(json!({"apiVersion": "svc.dpu.nvidia.com/v1alpha1", "kind": "DPUServiceList", "metadata": {}, "items": []}))));
            }
        }
        let server = async move {
            for (path, response) in expected {
                let (request, sender) = handle
                    .next_request()
                    .await
                    .expect("expected scoped request");
                assert_eq!(request.method(), "GET", "{mode}");
                assert_eq!(request.uri().path(), path, "{mode}");
                if path.ends_with("/dpuservices") {
                    let query: BTreeMap<_, _> =
                        url::form_urlencoded::parse(request.uri().query().unwrap().as_bytes())
                            .collect();
                    assert_eq!(
                        query.get("labelSelector").unwrap(),
                        "svc.dpu.nvidia.com/owned-by-dpudeployment=incident-test_deployment"
                    );
                }
                let code = if response.is_some() { 200 } else { 404 };
                let response = response.unwrap_or_else(|| json!({"apiVersion": "v1", "kind": "Status", "status": "Failure", "reason": "NotFound", "message": "missing", "code": 404}));
                sender.send_response(
                    Response::builder()
                        .status(code)
                        .body(Body::from(response.to_string().into_bytes()))
                        .unwrap(),
                );
            }
        };
        let (snapshot, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    sdk.snapshot_host_overview("node-host")
                        .await
                        .expect("incident snapshot")
                },
                server
            )
        })
        .await
        .expect("bounded API exchange");
        if mode == "missing-dpu" {
            assert_eq!(snapshot["missing_dpus"], json!(["node-host-device-card"]));
            assert_eq!(snapshot["overview"], json!([]));
            continue;
        }
        let view = &snapshot["overview"][0];
        assert_eq!(
            view["dpu"]["status"]["dpuReconfig"],
            json!({"inProgress": false, "round": 2, "completedRound": 1})
        );
        assert_eq!(
            view["dpu"]["status"]["agentStatus"]["rebootSequenceCount"],
            0
        );
        assert_eq!(
            view["dpu"]["status"]["agentStatus"]["lastObservedPendingNvconfig"]["devices"][0]["entries"]
                [0]["next_boot"],
            "2"
        );
        assert_eq!(
            view["dpu"]["status"]["outdated"]["timeStamp"],
            "2026-12-16T00:00:00Z"
        );
        assert_eq!(view["dpu"]["spec"]["bmcIP"], "192.0.2.3");
        assert_eq!(view["dpu_device"]["status"]["bmcIp"], "192.0.2.2");
        assert_eq!(
            view["dpu_device"]["metadata"]["labels"][DPU_MACHINE_ID_LABEL],
            "machine-id"
        );
        assert!(view["flavor"].is_null());
        assert_eq!(view["deployment"].is_null(), fallback);
        assert_eq!(
            view["bfb"]["metadata"]["name"],
            if fallback || mode == "desired-software" {
                "current-bfb"
            } else {
                "desired-bfb"
            }
        );
        assert_eq!(
            view["bluefield_software"].is_null(),
            mode != "desired-software"
        );
        // Legacy JSON consumers still receive their original summary alongside the overview.
        assert_eq!(snapshot["dpus"][0]["spec_bfb"], "current-bfb");
    }
}
