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

const testMachineValidationPluginImage = "nvcr.io/nvidia/dcgm:4.2.3@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

func TestAPIMachineValidationPlugin_Validate(t *testing.T) {
	tests := []struct {
		name      string
		plugin    APIMachineValidationPlugin
		wantField string
	}{
		{
			name:   "image and entrypoint accepted",
			plugin: APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi", "diag"}},
		},
		{
			name:      "missing image rejected",
			plugin:    APIMachineValidationPlugin{Entrypoint: []string{"/usr/bin/dcgmi"}},
			wantField: "image",
		},
		{
			name:      "missing entrypoint rejected",
			plugin:    APIMachineValidationPlugin{Image: testMachineValidationPluginImage},
			wantField: "entrypoint",
		},
		{
			name:      "empty entrypoint item rejected",
			plugin:    APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi", ""}},
			wantField: "entrypoint",
		},
		{
			name:      "image without a digest rejected",
			plugin:    APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}},
			wantField: "image",
		},
		{
			name:      "image with a short digest rejected",
			plugin:    APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm@sha256:abab", Entrypoint: []string{"/usr/bin/dcgmi"}},
			wantField: "image",
		},
		{
			name:      "image without a registry host rejected",
			plugin:    APIMachineValidationPlugin{Image: "nvidia/dcgm@sha256:" + strings.Repeat("ab", 32), Entrypoint: []string{"/usr/bin/dcgmi"}},
			wantField: "image",
		},
		{
			name:      "image with two digests rejected",
			plugin:    APIMachineValidationPlugin{Image: testMachineValidationPluginImage + "@sha256:" + strings.Repeat("ab", 32), Entrypoint: []string{"/usr/bin/dcgmi"}},
			wantField: "image",
		},
		{
			name:   "image on a registry with a port accepted",
			plugin: APIMachineValidationPlugin{Image: "registry:5000/dcgm@sha256:" + strings.Repeat("ab", 32), Entrypoint: []string{"/usr/bin/dcgmi"}},
		},
		{
			name:      "full host access without privileged rejected",
			plugin:    APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}, HostAccessFull: true},
			wantField: "privileged",
		},
		{
			name:   "privileged full host access accepted",
			plugin: APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}, Privileged: true, HostAccessFull: true},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.plugin.Validate()
			if tc.wantField == "" {
				assert.NoError(t, err)
				return
			}
			var fieldErrors validation.Errors
			require.ErrorAs(t, err, &fieldErrors)
			assert.Contains(t, fieldErrors, tc.wantField)
		})
	}
}

func TestAPIMachineValidationPlugin_ToProto(t *testing.T) {
	tests := []struct {
		name   string
		plugin *APIMachineValidationPlugin
		want   *corev1.MachineValidationPlugin
	}{
		{
			name: "nil plugin",
		},
		{
			name:   "nil parameters map to empty parameters JSON",
			plugin: &APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}},
			want:   &corev1.MachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}},
		},
		{
			name:   "empty parameters map to an empty JSON object",
			plugin: &APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}, Parameters: map[string]json.RawMessage{}},
			want:   &corev1.MachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}, ParametersJson: "{}"},
		},
		{
			name: "all fields mapped",
			plugin: &APIMachineValidationPlugin{
				Image:          testMachineValidationPluginImage,
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				Parameters:     map[string]json.RawMessage{"level": json.RawMessage("3"), "serial": json.RawMessage("9007199254740993"), "gpus": json.RawMessage(`["0","1"]`)},
				Privileged:     true,
				HostAccessFull: true,
			},
			want: &corev1.MachineValidationPlugin{
				Image:          testMachineValidationPluginImage,
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				ParametersJson: `{"gpus":["0","1"],"level":3,"serial":9007199254740993}`,
				Privileged:     true,
				HostAccessFull: true,
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := tc.plugin.ToProto()
			assert.True(t, proto.Equal(tc.want, got), "got %v", got)
		})
	}
}

func TestNewAPIMachineValidationPlugin(t *testing.T) {
	tests := []struct {
		name  string
		proto *corev1.MachineValidationPlugin
		want  *APIMachineValidationPlugin
	}{
		{
			name: "nil plugin",
		},
		{
			name:  "empty parameters JSON maps to nil parameters",
			proto: &corev1.MachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}},
			want:  &APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}},
		},
		{
			name:  "invalid parameters JSON maps to nil parameters",
			proto: &corev1.MachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}, ParametersJson: "["},
			want:  &APIMachineValidationPlugin{Image: testMachineValidationPluginImage, Entrypoint: []string{"/usr/bin/dcgmi"}},
		},
		{
			name: "all fields mapped",
			proto: &corev1.MachineValidationPlugin{
				Image:          testMachineValidationPluginImage,
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				ParametersJson: `{"level":3,"serial":9007199254740993,"gpus":["0","1"]}`,
				Privileged:     true,
				HostAccessFull: true,
				Type:           "container",
			},
			want: &APIMachineValidationPlugin{
				Image:          testMachineValidationPluginImage,
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				Parameters:     map[string]json.RawMessage{"level": json.RawMessage("3"), "serial": json.RawMessage("9007199254740993"), "gpus": json.RawMessage(`["0","1"]`)},
				Privileged:     true,
				HostAccessFull: true,
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			assert.Equal(t, tc.want, NewAPIMachineValidationPlugin(tc.proto))
		})
	}
}
