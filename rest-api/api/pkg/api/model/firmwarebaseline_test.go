// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"strings"
	"testing"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	baselineSiteID   = "11111111-1111-4111-8111-111111111111"
	baselineManifest = ` {
		"ProductName": "GB200NVL_72x1",
		"Milestones": [{"Name":" M1 ","BoardSKUs":[
			{"Type":"Compute Node","Components":{"Firmware":[{"Component":"BMC","Version":"1.0","Type":"Prod"}]}},
			{"Type":"Switch Tray","Components":{"Firmware":[{"Component":"BMC","Version":"1.0","Type":"Prod"}]}},
			{"Type":"Power Shelf","Components":{"Firmware":[{"Component":"PMC","Version":"1.0","Type":"Prod"}]}}
		]}]
	} `
)

func TestAPIFirmwareBaselineCreateOrUpdateRequest_Validate(t *testing.T) {
	rack := APIFirmwareBaselineScope{RackID: new("rack-1")}
	tests := []struct {
		name     string
		siteID   string
		manifest string
		scope    APIFirmwareBaselineScope
		errPath  string
	}{
		{"valid request", baselineSiteID, baselineManifest, rack, ""},
		// Manifest content is Core's to validate, so REST forwards it unparsed.
		{"manifest content left to Core", baselineSiteID, `{"Milestones":[]}`, rack, ""},
		{"missing site", "", baselineManifest, rack, "siteId"},
		{"invalid site", "site", baselineManifest, rack, "siteId"},
		{"missing manifest", baselineSiteID, "", rack, "manifest"},
		{"manifest at the size limit", baselineSiteID, strings.Repeat("x", FirmwareBaselineManifestMaxBytes), rack, ""},
		{"manifest over the size limit", baselineSiteID, strings.Repeat("x", FirmwareBaselineManifestMaxBytes+1), rack, "manifest: must not exceed 1700000 bytes"},
		{"missing scope", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{}, "scope"},
		{"multiple selectors", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{RackID: new("rack-1"), RackProfileID: new("profile-1")}, "exactly one"},
		{"blank profile", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{RackProfileID: new("  ")}, "rackProfileId"},
		{"empty rack", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{RackID: new("")}, "rackId"},
		{"missing vendor", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{VendorModel: &APIFirmwareBaselineVendorModel{Model: "R760"}}, "vendor:"},
		{"blank model", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{VendorModel: &APIFirmwareBaselineVendorModel{Vendor: "Dell", Model: "\t"}}, "model:"},
		{"empty device", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{DeviceID: new("")}, "deviceId"},
		{"DPU", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{DeviceID: new("fm100dt038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg")}, "deviceId"},
		{"predicted host", baselineSiteID, baselineManifest, APIFirmwareBaselineScope{DeviceID: new("fm100pt038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg")}, "deviceId"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			req := APIFirmwareBaselineCreateOrUpdateRequest{SiteID: tc.siteID, Manifest: tc.manifest, Scope: tc.scope}
			err := req.Validate()
			if tc.errPath == "" {
				require.NoError(t, err)
				return
			}
			require.ErrorAs(t, err, &validation.Errors{})
			assert.ErrorContains(t, err, tc.errPath)
		})
	}
}

func TestAPIFirmwareBaselineCreateOrUpdateRequest_ToProto(t *testing.T) {
	const (
		hostID   = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
		switchID = "sw100nt038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
		shelfID  = "ps100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
	)
	tests := []struct {
		name  string
		scope APIFirmwareBaselineScope
		want  *corev1.FirmwareBaselineScope
	}{
		{
			"rack profile", APIFirmwareBaselineScope{RackProfileID: new("profile-1")},
			&corev1.FirmwareBaselineScope{Scope: &corev1.FirmwareBaselineScope_RackProfileId{RackProfileId: &corev1.RackProfileId{Id: "profile-1"}}},
		},
		{
			"vendor and model", APIFirmwareBaselineScope{VendorModel: &APIFirmwareBaselineVendorModel{Vendor: "Dell", Model: "R760"}},
			&corev1.FirmwareBaselineScope{Scope: &corev1.FirmwareBaselineScope_VendorModel{VendorModel: &corev1.FirmwareBaselineVendorModel{Vendor: "Dell", Model: "R760"}}},
		},
		{
			"rack", APIFirmwareBaselineScope{RackID: new("rack-1")},
			&corev1.FirmwareBaselineScope{Scope: &corev1.FirmwareBaselineScope_RackId{RackId: &corev1.RackId{Id: "rack-1"}}},
		},
		{
			"host", APIFirmwareBaselineScope{DeviceID: new(hostID)},
			&corev1.FirmwareBaselineScope{Scope: &corev1.FirmwareBaselineScope_DeviceId{DeviceId: &corev1.DeviceId{
				Value: &corev1.DeviceId_MachineId{MachineId: &corev1.MachineId{Id: hostID}},
			}}},
		},
		{
			"switch", APIFirmwareBaselineScope{DeviceID: new(switchID)},
			&corev1.FirmwareBaselineScope{Scope: &corev1.FirmwareBaselineScope_DeviceId{DeviceId: &corev1.DeviceId{
				Value: &corev1.DeviceId_SwitchId{SwitchId: &corev1.SwitchId{Id: switchID}},
			}}},
		},
		{
			"power shelf", APIFirmwareBaselineScope{DeviceID: new(shelfID)},
			&corev1.FirmwareBaselineScope{Scope: &corev1.FirmwareBaselineScope_DeviceId{DeviceId: &corev1.DeviceId{
				Value: &corev1.DeviceId_PowerShelfId{PowerShelfId: &corev1.PowerShelfId{Id: shelfID}},
			}}},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			req := APIFirmwareBaselineCreateOrUpdateRequest{SiteID: baselineSiteID, Manifest: baselineManifest, Scope: tc.scope}
			require.NoError(t, req.Validate())
			want := &corev1.SetFirmwareBaselineRequest{Manifest: baselineManifest, Scope: tc.want}
			got := req.ToProto()
			require.True(t, proto.Equal(want, got), "want %v, got %v", want, got)

			scope := APIFirmwareBaselineScope{RackID: new("previous")}
			scope.FromProto(got.GetScope())
			assert.Equal(t, tc.scope, scope)
		})
	}
}

func TestAPIFirmwareBaselineResponse_FromProto(t *testing.T) {
	current := &corev1.FirmwareBaselineId{Id: "GB200NVL_72x1_M2"}
	prior := &corev1.FirmwareBaselineId{Id: "GB200NVL_72x1_M1"}
	tests := []struct {
		name string
		in   *corev1.SetFirmwareBaselineResponse
		want string
	}{
		{
			name: "changes, retained baseline and narrower override",
			in: &corev1.SetFirmwareBaselineResponse{
				BaselineId: current,
				Assignments: []*corev1.FirmwareBaselineAssignmentResult{
					{
						DeviceType:         corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_COMPUTE,
						Change:             corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_REPLACED,
						BaselineId:         current,
						PreviousBaselineId: prior,
					},
					{
						DeviceType: corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_SWITCH,
						Change:     corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_SET,
						BaselineId: current,
					},
					{
						DeviceType: corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_POWER_SHELF,
						Change:     corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_KEPT,
						BaselineId: prior,
					},
				},
				OverridingAssignments: []*corev1.FirmwareBaselineAssignment{{
					Scope:      &corev1.FirmwareBaselineScope{Scope: &corev1.FirmwareBaselineScope_RackId{RackId: &corev1.RackId{Id: "rack-1"}}},
					DeviceType: corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_COMPUTE,
					BaselineId: prior,
				}},
				Warnings: []string{"unversioned board", "unsupported board"},
			},
			want: `{
				"baselineId":"GB200NVL_72x1_M2",
				"assignments":[
					{"deviceType":"Compute","change":"Replaced","baselineId":"GB200NVL_72x1_M2","previousBaselineId":"GB200NVL_72x1_M1"},
					{"deviceType":"Switch","change":"Set","baselineId":"GB200NVL_72x1_M2","previousBaselineId":null},
					{"deviceType":"PowerShelf","change":"Kept","baselineId":"GB200NVL_72x1_M1","previousBaselineId":null}
				],
				"overridingAssignments":[{
					"scope":{"rackId":"rack-1","rackProfileId":null,"vendorModel":null,"deviceId":null},
					"deviceType":"Compute","baselineId":"GB200NVL_72x1_M1"
				}],
				"warnings":["unversioned board","unsupported board"]
			}`,
		},
		{
			name: "unchanged with no overrides or warnings",
			in: &corev1.SetFirmwareBaselineResponse{
				BaselineId: current,
				Assignments: []*corev1.FirmwareBaselineAssignmentResult{{
					DeviceType: corev1.RackCapabilityType_RACK_CAPABILITY_TYPE_COMPUTE,
					Change:     corev1.FirmwareBaselineAssignmentChange_FIRMWARE_BASELINE_ASSIGNMENT_CHANGE_UNCHANGED,
					BaselineId: current,
				}},
			},
			want: `{
				"baselineId":"GB200NVL_72x1_M2",
				"assignments":[{"deviceType":"Compute","change":"Unchanged","baselineId":"GB200NVL_72x1_M2","previousBaselineId":null}],
				"overridingAssignments":[],"warnings":[]
			}`,
		},
		{
			name: "unknown enum values do not expose Core numbers",
			in: &corev1.SetFirmwareBaselineResponse{
				BaselineId: current,
				Assignments: []*corev1.FirmwareBaselineAssignmentResult{{
					DeviceType: corev1.RackCapabilityType(99),
					Change:     corev1.FirmwareBaselineAssignmentChange(99),
					BaselineId: current,
				}},
			},
			want: `{
				"baselineId":"GB200NVL_72x1_M2",
				"assignments":[{"deviceType":"","change":"","baselineId":"GB200NVL_72x1_M2","previousBaselineId":null}],
				"overridingAssignments":[],"warnings":[]
			}`,
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			var resp APIFirmwareBaselineResponse
			resp.FromProto(tc.in)
			got, err := json.Marshal(resp)
			require.NoError(t, err)
			assert.JSONEq(t, tc.want, string(got))
		})
	}
}
