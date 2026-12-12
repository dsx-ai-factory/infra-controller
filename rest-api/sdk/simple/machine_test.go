// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package simple

import (
	"encoding/json"
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/sdk/standard"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestMachineFromStandardIncludesScoutVersion(t *testing.T) {
	version := "2.6.1"
	hostname := "node-1.example.com"
	apiMachine := standard.NewMachineWithDefaults()
	apiMachine.SetScoutVersion(version)
	apiMachine.SetHostname(hostname)

	tests := []struct {
		name         string
		apiMachine   standard.Machine
		want         *string
		wantHostname *string
	}{
		{
			name:         "returns reported version and hostname",
			apiMachine:   *apiMachine,
			want:         &version,
			wantHostname: &hostname,
		},
		{
			name:         "returns nil when version and hostname are unknown",
			apiMachine:   *standard.NewMachineWithDefaults(),
			want:         nil,
			wantHostname: nil,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			machine := machineFromStandard(tt.apiMachine)

			assert.Equal(t, tt.want, machine.ScoutVersion)
			assert.Equal(t, tt.wantHostname, machine.Hostname)

			response, err := json.Marshal(machine)
			require.NoError(t, err)

			var fields map[string]interface{}
			require.NoError(t, json.Unmarshal(response, &fields))
			assert.NotContains(t, fields, "lastScoutObservedVersion")
			_, found := fields["scoutVersion"]
			assert.True(t, found)
		})
	}
}
