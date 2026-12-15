// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"fmt"
	"testing"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"
)

func TestAPIMachineValidationTestCreateRequest_Validate(t *testing.T) {
	plugin := func() *APIMachineValidationPlugin {
		return &APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi", "diag"}}
	}
	tests := []struct {
		desc                    string
		obj                     APIMachineValidationTestCreateRequest
		expectErr               bool
		expectedValidationField string
		expectedValidationError string
	}{
		{
			desc:      "no error",
			obj:       APIMachineValidationTestCreateRequest{Name: "test-1", Command: "/bin/sh/test1", Args: "-p 12"},
			expectErr: false,
		},
		{
			desc:      "error no Name",
			obj:       APIMachineValidationTestCreateRequest{Command: "/bin/sh/test1", Args: "-p 12"},
			expectErr: true,
		},
		{
			desc:      "error no Command",
			obj:       APIMachineValidationTestCreateRequest{Name: "test-1", Args: "-p 12"},
			expectErr: true,
		},
		{
			desc:      "error no args",
			obj:       APIMachineValidationTestCreateRequest{Name: "test-1", Command: "/bin/sh/test1"},
			expectErr: true,
		},
		{
			desc: "no error for plugin without command and args",
			obj: APIMachineValidationTestCreateRequest{
				Name:        "dcgm-diag",
				Description: cutil.GetPtr("DCGM diagnostics"),
				Timeout:     cutil.GetPtr(int64(1800)),
				Plugin: &APIMachineValidationPlugin{
					Image:          testMachineValidationPluginImage,
					Entrypoint:     []string{"/usr/bin/dcgmi", "diag", "-r", "3"},
					Parameters:     map[string]json.RawMessage{"level": json.RawMessage("3")},
					Privileged:     true,
					HostAccessFull: true,
				},
			},
			expectErr: false,
		},
		{
			desc:                    "error plugin without Name",
			obj:                     APIMachineValidationTestCreateRequest{Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "name",
		},
		{
			desc:                    "error plugin without image",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", Plugin: &APIMachineValidationPlugin{Entrypoint: []string{"/usr/bin/dcgmi"}}},
			expectErr:               true,
			expectedValidationField: "plugin",
		},
		{
			desc:                    "error plugin with command",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", Command: "/bin/sh", Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "command",
			expectedValidationError: validationErrorMachineValidationPluginLegacyField,
		},
		{
			desc:                    "error plugin with args",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", Args: "-p 12", Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "args",
			expectedValidationError: validationErrorMachineValidationPluginLegacyField,
		},
		{
			desc:                    "error plugin with empty containerImgName",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", ContainerImgName: cutil.GetPtr(""), Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "containerImgName",
			expectedValidationError: validationErrorMachineValidationPluginLegacyField,
		},
		{
			desc:                    "error plugin with isExecuteInHost false",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", IsExecuteInHost: cutil.GetPtr(false), Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "isExecuteInHost",
			expectedValidationError: validationErrorMachineValidationPluginLegacyField,
		},
		{
			desc:                    "error plugin with containerArgs",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", ContainerArgs: cutil.GetPtr("--gpus all"), Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "containerArgs",
			expectedValidationError: validationErrorMachineValidationPluginLegacyField,
		},
		{
			desc:                    "error plugin with isEnabled false",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", IsEnabled: cutil.GetPtr(false), Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "isEnabled",
			expectedValidationError: validationErrorMachineValidationPluginEnablement,
		},
		{
			desc:                    "error plugin with zero timeout",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", Timeout: cutil.GetPtr(int64(0)), Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "timeout",
			expectedValidationError: validationErrorMachineValidationPluginTimeout,
		},
		{
			desc:                    "error plugin with too long timeout",
			obj:                     APIMachineValidationTestCreateRequest{Name: "dcgm-diag", Timeout: cutil.GetPtr(int64(86401)), Plugin: plugin()},
			expectErr:               true,
			expectedValidationField: "timeout",
			expectedValidationError: validationErrorMachineValidationPluginTimeout,
		},
		{
			desc: "no error for plugin with the longest timeout",
			obj:  APIMachineValidationTestCreateRequest{Name: "dcgm-diag", Timeout: cutil.GetPtr(int64(86400)), Plugin: plugin()},
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			err := tc.obj.Validate()
			assert.Equal(t, tc.expectErr, err != nil)
			if tc.expectedValidationField != "" {
				var fieldErrors validation.Errors
				require.ErrorAs(t, err, &fieldErrors)
				require.Contains(t, fieldErrors, tc.expectedValidationField)
				if tc.expectedValidationError != "" {
					assert.EqualError(t, fieldErrors[tc.expectedValidationField], tc.expectedValidationError)
				}
			}
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}

func TestAPIMachineValidationTestCreateRequest_ToProto(t *testing.T) {
	tests := []struct {
		name string
		obj  APIMachineValidationTestCreateRequest
		want *corev1.MachineValidationTestAddRequest
	}{
		{
			name: "legacy test has no plugin",
			obj:  APIMachineValidationTestCreateRequest{Name: "test-1", Command: "/bin/sh/test1", Args: "-p 12", IsEnabled: cutil.GetPtr(true)},
			want: &corev1.MachineValidationTestAddRequest{Name: "test-1", Command: "/bin/sh/test1", Args: "-p 12", IsEnabled: cutil.GetPtr(true)},
		},
		{
			name: "plugin test maps the plugin",
			obj: APIMachineValidationTestCreateRequest{
				Name:    "dcgm-diag",
				Timeout: cutil.GetPtr(int64(1800)),
				Plugin: &APIMachineValidationPlugin{
					Image:          testMachineValidationPluginImage,
					Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
					Parameters:     map[string]json.RawMessage{"level": json.RawMessage("3")},
					Privileged:     true,
					HostAccessFull: true,
				},
			},
			want: &corev1.MachineValidationTestAddRequest{
				Name:    "dcgm-diag",
				Timeout: cutil.GetPtr(int64(1800)),
				Plugin: &corev1.MachineValidationPlugin{
					Image:          testMachineValidationPluginImage,
					Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
					ParametersJson: `{"level":3}`,
					Privileged:     true,
					HostAccessFull: true,
				},
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.True(t, proto.Equal(tc.want, tc.obj.ToProto()), "got %v", tc.obj.ToProto())
		})
	}
}

func TestAPIMachineValidationTestUpdateRequest_EnablementOnly(t *testing.T) {
	enabled := true
	name := "dcgm-diag"
	tests := []struct {
		desc string
		obj  APIMachineValidationTestUpdateRequest
		want bool
	}{
		{desc: "isEnabled alone", obj: APIMachineValidationTestUpdateRequest{IsEnabled: &enabled}, want: true},
		{desc: "isEnabled with siteId", obj: APIMachineValidationTestUpdateRequest{IsEnabled: &enabled, SiteID: "site-a"}, want: true},
		{desc: "isEnabled with another field", obj: APIMachineValidationTestUpdateRequest{IsEnabled: &enabled, Name: &name}},
		{desc: "another field without isEnabled", obj: APIMachineValidationTestUpdateRequest{Name: &name}},
		{desc: "empty request", obj: APIMachineValidationTestUpdateRequest{SiteID: "site-a"}},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			assert.Equal(t, tc.want, tc.obj.EnablementOnly())
		})
	}
}

func TestNewAPIMachineValidationTest(t *testing.T) {
	tests := []struct {
		name                 string
		proto                *corev1.MachineValidationTest
		wantPlugin           *APIMachineValidationPlugin
		wantFullHostApproved bool
	}{
		{
			name:  "legacy test has null plugin",
			proto: &corev1.MachineValidationTest{TestId: "test-1", Version: "V1-T1", Command: "/bin/sh/test1"},
		},
		{
			name: "plugin test maps plugin and full host approval",
			proto: &corev1.MachineValidationTest{
				TestId:           "forge_dcgm-diag",
				Version:          "V2-T1764547200000000",
				FullHostApproved: true,
				Plugin: &corev1.MachineValidationPlugin{
					Image:          testMachineValidationPluginImage,
					Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
					ParametersJson: `{"level":3}`,
					Privileged:     true,
					HostAccessFull: true,
				},
			},
			wantPlugin: &APIMachineValidationPlugin{
				Image:          testMachineValidationPluginImage,
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				Parameters:     map[string]json.RawMessage{"level": json.RawMessage("3")},
				Privileged:     true,
				HostAccessFull: true,
			},
			wantFullHostApproved: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := NewAPIMachineValidationTest(tc.proto)
			assert.Equal(t, tc.proto.GetTestId(), got.TestID)
			assert.Equal(t, tc.proto.GetVersion(), got.Version)
			assert.Equal(t, tc.wantPlugin, got.Plugin)
			assert.Equal(t, tc.wantFullHostApproved, got.FullHostApproved)
		})
	}
}

func TestAPIMachineValidationExternalConfigCreateRequest_Validate(t *testing.T) {
	tests := []struct {
		desc      string
		obj       APIMachineValidationExternalConfigCreateRequest
		expectErr bool
	}{
		{
			desc:      "no error",
			obj:       APIMachineValidationExternalConfigCreateRequest{Name: "test-1", Description: cutil.GetPtr("test description"), Config: []byte{0, 1, 12}},
			expectErr: false,
		},
		{
			desc:      "no error with no description",
			obj:       APIMachineValidationExternalConfigCreateRequest{Name: "test-1", Config: []byte{0, 1, 12}},
			expectErr: false,
		},
		{
			desc:      "error no Name",
			obj:       APIMachineValidationExternalConfigCreateRequest{Config: []byte{0, 1, 12}},
			expectErr: true,
		},
		{
			desc:      "error no Config",
			obj:       APIMachineValidationExternalConfigCreateRequest{Name: "test-1"},
			expectErr: true,
		},
	}
	for _, tc := range tests {
		t.Run(tc.desc, func(t *testing.T) {
			err := tc.obj.Validate()
			assert.Equal(t, tc.expectErr, err != nil)
			if err != nil {
				fmt.Println(err.Error())
			}
		})
	}
}
