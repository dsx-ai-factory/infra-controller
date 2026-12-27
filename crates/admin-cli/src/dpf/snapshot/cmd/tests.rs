// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use serde_json::json;

use super::render_overview;

#[test]
fn incident_output_retains_diagnostics_and_nvconfig_across_devices() {
    let long_message =
        "desired flavor differs from old flavor; another reset was ignored. ".repeat(5);
    let condition = |status| {
        json!({"type": "RebootHandled", "status": status, "reason": "PendingNvconfig",
        "message": long_message, "lastTransitionTime": "hidden-condition-time", "observedGeneration": 999})
    };
    let snapshot = json!({"namespace": "custom-dpf", "dpu_node": {}, "overview": [{
        "dpu": {"metadata": {"name": "dpu-one"}, "spec": {"dpuDeviceName": "device-one", "dpuNodeName": "node-one", "bmcIP": "192.0.2.1"},
            "status": {"phase": "Ready", "observedGeneration": 7,
                "dpuReconfig": {"inProgress": false, "round": 2, "completedRound": 1},
                "outdated": {"reason": "ConfigChanged", "timeStamp": "2026-12-16T00:00:00Z", "message": long_message},
                "conditions": [condition("True"), condition("False"), condition("Unknown")], "operationalConditions": [],
                "agentStatus": {"initialBootID": "initial-boot", "rebootMethod": "NoAction", "rebootSequenceCount": 0,
                    "conditions": [condition("True")], "preInstall": {"conditions": [condition("Unknown")]},
                    "lastObservedPendingNvconfig": {"bootID": "boot-39b1", "devices": [
                        {"device": "0000:03:00.0", "entries": [
                            {"name": "VIRTIO_BLK_EMULATION_NUM_MSIX", "default": "2", "current": "0", "next_boot": "2"},
                            {"name": "VIRTIO_FS_EMULATION_NUM_MSIX", "default": "2", "current": "0", "next_boot": "2"}]},
                        {"device": "0000:03:00.1", "entries": [
                            {"name": "VIRTIO_NET_EMULATION_NUM_MSIX", "default": "2", "current": "0", "next_boot": "2"}]}]}}}},
        "dpu_device": {"metadata": {"name": "device-one", "labels": {"carbide.nvidia.com/dpu-machine-id": "machine-id"}},
            "spec": {"bmcIp": "192.0.2.2", "bmcPort": 443, "serialNumber": "serial"}, "status": {"bmcIp": "192.0.2.3", "bmcPort": 444}},
        "dpu_node": {"metadata": {"name": "node-one", "annotations": {"z-last": "last", "a-first": "first"},
            "labels": {"carbide.nvidia.com/host-bmc-ip": "192.0.2.4"}}, "spec": {"dpus": [{"name": "device-one"}]}, "status": {"kubeNodeRef": "worker"}},
        "services": ["agent-one", "fmds-one"], "bfb": null
    }]});
    let output = render_overview(&snapshot, false);
    assert_tables_aligned(&output);
    let ansi = regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap();
    assert_eq!(
        ansi.replace_all(&render_overview(&snapshot, true), ""),
        output
    );
    for (key, value) in [
        ("Machine ID", "machine-id"),
        ("Phase", "Ready"),
        ("spec.bmcIP", "192.0.2.1"),
        ("spec.bmcIp", "192.0.2.2"),
        ("status.bmcPort", "444"),
        ("status.observedGeneration", "7"),
        ("timeStamp", "2026-12-16T00:00:00Z"),
        ("rebootSequenceCount", "0"),
        ("rebootMethod", "NoAction"),
        ("initialBootID", "initial-boot"),
        ("inProgress", "false"),
        ("round", "2"),
        ("completedRound", "1"),
        ("Host BMC IP", "192.0.2.4"),
    ] {
        assert_row(&output, &[key, value]);
    }
    for status in ["True", "False", "Unknown"] {
        assert_row(&output, &["RebootHandled", status, "PendingNvconfig"]);
    }
    for name in [
        "VIRTIO_BLK_EMULATION_NUM_MSIX",
        "VIRTIO_FS_EMULATION_NUM_MSIX",
        "VIRTIO_NET_EMULATION_NUM_MSIX",
    ] {
        assert_row(&output, &[name, "2", "0", "2"]);
    }
    for text in [
        "Agent conditions",
        "Boot ID: boot-39b1",
        "Device: 0000:03:00.0",
        "Device: 0000:03:00.1",
        "DPUServices (2)",
        "Operational conditions: none",
        "Conditions: not reported",
        "BFB: Not found",
        "WARNING: DPU reports outdated configuration",
    ] {
        assert!(output.contains(text), "missing {text}: {output}");
    }
    assert!(output.find("Outdated status").unwrap() < output.find("Lifecycle conditions").unwrap());
    assert!(output.find("a-first").unwrap() < output.find("z-last").unwrap());
    assert!(!output.contains("hidden-condition-time"));
    assert!(!output.contains("999"));
    assert!(output.lines().all(|line| line.chars().count() <= 108));
    let unwrapped = output
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();
    let message = long_message
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();
    assert_eq!(
        unwrapped.matches(&message).count(),
        6,
        "all diagnostic messages survive wrapping"
    );
}

#[test]
fn absent_and_null_status_are_not_reported_as_current_or_empty() {
    for optional in [
        json!({}),
        json!({"outdated": null, "agentStatus": null, "conditions": null}),
    ] {
        let output = render_overview(&json!({"overview": [{"dpu": {"status": optional}}]}), false);
        assert!(
            output
                .lines()
                .any(|line| line == "Outdated status: not reported")
        );
        assert!(output.contains("Lifecycle conditions: not reported"));
        assert!(output.contains("Operational conditions: not reported"));
        assert!(output.contains("Agent conditions: not reported"));
        assert!(!output.contains("Last observed pending NVCONFIG"));
        assert!(!output.contains("DPU reconfiguration"));
        assert!(!output.contains("rebootSequenceCount"));
        assert!(output.contains("DPUServices: not reported"));
    }
    let output = render_overview(
        &json!({"overview": [{"dpu": {"status": {"conditions": [], "agentStatus": {"conditions": [], "lastObservedPendingNvconfig": null}}}, "services": []}]}),
        false,
    );
    assert!(output.contains("Lifecycle conditions: none"));
    assert!(output.contains("Agent conditions: none"));
    assert!(output.contains("DPUServices (0)"));
    assert!(!output.contains("Last observed pending NVCONFIG"));
}

fn assert_row(output: &str, expected: &[&str]) {
    assert!(
        output
            .lines()
            .filter_map(|line| line.strip_prefix('|')?.strip_suffix('|'))
            .any(|line| line.split('|').map(str::trim).collect::<Vec<_>>() == expected),
        "missing row {expected:?}: {output}"
    );
}

#[test]
fn terminal_colors_preserve_warning_text_and_all_diagnostics() {
    let payload = json!({"overview": [{"dpu": {"status": {"phase": "Ready",
        "operationalConditions": [
            {"type": "NodeProblemsReady", "status": "False", "reason": "NodeProblemDetectorNotReady", "message": "node problem detector is not ready"},
            {"type": "DPUServiceCriticalPodsReady", "status": "True", "reason": "AllPodsReady"},
            {"type": "DPUServiceNonCriticalPodsReady", "status": "True", "reason": "AllPodsReady"},
            {"type": "DPUServiceInterfacesReady", "status": "True", "reason": "AllServiceInterfacesReady"},
            {"type": "DPUServiceChainsReady", "status": "False", "reason": "ServiceChainsNotReady"},
            {"type": "OperationalReady", "status": "False", "reason": "NotReady"},
            {"type": "AgentReady", "status": "Unknown", "reason": "Waiting"}],
        "agentStatus": {"conditions": [{"type": "RebootHandled", "status": "True", "reason": "Ignored", "message": "another reset was ignored"}]}}}}]});
    let plain = render_overview(&payload, false);
    let colored = render_overview(&payload, true);
    assert!(!plain.contains('\u{1b}'));
    assert!(colored.contains('\u{1b}'));
    for (code, status) in [(31, "False"), (32, "True"), (33, "Unknown")] {
        let pattern = format!(r"\x1b\[{code}m\s*{status}\s*\x1b\[");
        assert!(
            regex::Regex::new(&pattern).unwrap().is_match(&colored),
            "missing color for {status}"
        );
    }
    assert!(colored.contains("\u{1b}[31mNodeProblemsReady [False]:"));
    assert!(colored.contains("\u{1b}[32mRebootHandled [True]:"));
    let ansi = regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap();
    assert_eq!(ansi.replace_all(&colored, ""), plain);
    assert_tables_aligned(&plain);
    assert!(plain.contains("Outdated status: not reported"));
    assert!(plain.contains("another reset was ignored"));
}

fn assert_tables_aligned(output: &str) {
    let mut border = None;
    for line in output.lines() {
        if line.starts_with('+') {
            border = Some(
                line.chars()
                    .enumerate()
                    .filter_map(|(index, ch)| (ch == '+').then_some(index))
                    .collect::<Vec<_>>(),
            );
        } else if line.starts_with('|') {
            let separators = line
                .chars()
                .enumerate()
                .filter_map(|(index, ch)| (ch == '|').then_some(index))
                .collect::<Vec<_>>();
            assert_eq!(border.as_ref(), Some(&separators), "misaligned row: {line}");
        } else {
            border = None;
        }
    }
}

#[test]
fn blank_fields_and_empty_message_blocks_are_omitted() {
    let payload = json!({"overview": [{
        "dpu": {"metadata": {"name": "selected-dpu"}, "spec": {"bmcIP": " \t"}, "status": {
            "conditions": [
                {"type": "Ready", "status": "True", "reason": "Ready", "message": ""},
                {"type": "BFBPrepared", "status": "True", "reason": "Prepared", "message": " \n\t"},
                {"type": "OSInstalled", "status": "True", "reason": "Installed", "message": "OS installed, waiting for the DPU agent to start"}],
            "agentStatus": {"kubeletVersion": " ", "rebootSequenceCount": 0, "hostOSInit": {}, "preInstall": {"agentReported": null},
                "lastObservedPendingNvconfig": {"bootID": "", "devices": []}}}},
        "dpu_node": {"metadata": {"annotations": {"blank": ""}}}
    }]});
    let output = render_overview(&payload, false);
    for omitted in [
        "Ready [True]:",
        "BFBPrepared [True]:",
        "spec.bmcIP",
        "kubeletVersion",
        "hostOSInit",
        "preInstall",
        "Last observed pending NVCONFIG",
        "DPUNode annotations",
    ] {
        assert!(
            !output.contains(omitted),
            "empty field remains: {omitted}: {output}"
        );
    }
    assert_row(&output, &["Ready", "True", "Ready"]);
    assert_row(&output, &["BFBPrepared", "True", "Prepared"]);
    assert_row(&output, &["rebootSequenceCount", "0"]);
    assert!(output.contains("OSInstalled [True]:"));
    assert!(output.contains("OS installed, waiting for the DPU agent to start"));
    assert_tables_aligned(&output);
}
