// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"testing"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestAPIMachineValidationPlugin_Validate(t *testing.T) {
	tests := []struct {
		name      string
		plugin    APIMachineValidationPlugin
		wantField string
	}{
		{
			name:   "image and entrypoint accepted",
			plugin: APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi", "diag"}},
		},
		{
			name:      "missing image rejected",
			plugin:    APIMachineValidationPlugin{Entrypoint: []string{"/usr/bin/dcgmi"}},
			wantField: "image",
		},
		{
			name:      "missing entrypoint rejected",
			plugin:    APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3"},
			wantField: "entrypoint",
		},
		{
			name:      "empty entrypoint item rejected",
			plugin:    APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi", ""}},
			wantField: "entrypoint",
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
			plugin: &APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}},
			want:   &corev1.MachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}},
		},
		{
			name:   "empty parameters map to an empty JSON object",
			plugin: &APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}, Parameters: map[string]interface{}{}},
			want:   &corev1.MachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}, ParametersJson: "{}"},
		},
		{
			name: "all fields mapped",
			plugin: &APIMachineValidationPlugin{
				Image:          "nvcr.io/nvidia/dcgm:4.2.3",
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				Parameters:     map[string]interface{}{"level": float64(3), "gpus": []interface{}{"0", "1"}},
				Privileged:     true,
				HostAccessFull: true,
			},
			want: &corev1.MachineValidationPlugin{
				Image:          "nvcr.io/nvidia/dcgm:4.2.3",
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				ParametersJson: `{"gpus":["0","1"],"level":3}`,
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
			proto: &corev1.MachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}},
			want:  &APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}},
		},
		{
			name:  "invalid parameters JSON maps to nil parameters",
			proto: &corev1.MachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}, ParametersJson: "["},
			want:  &APIMachineValidationPlugin{Image: "nvcr.io/nvidia/dcgm:4.2.3", Entrypoint: []string{"/usr/bin/dcgmi"}},
		},
		{
			name: "all fields mapped",
			proto: &corev1.MachineValidationPlugin{
				Image:          "nvcr.io/nvidia/dcgm:4.2.3",
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				ParametersJson: `{"level":3,"gpus":["0","1"]}`,
				Privileged:     true,
				HostAccessFull: true,
				Type:           "container",
			},
			want: &APIMachineValidationPlugin{
				Image:          "nvcr.io/nvidia/dcgm:4.2.3",
				Entrypoint:     []string{"/usr/bin/dcgmi", "diag"},
				Parameters:     map[string]interface{}{"level": float64(3), "gpus": []interface{}{"0", "1"}},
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
