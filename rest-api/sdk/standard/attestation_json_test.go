// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"encoding/json"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestAttestationResponses_UnmarshalJSON(t *testing.T) {
	tests := []struct {
		name             string
		payload          string
		newResponse      func() any
		requiredNonNull  string
		nullableFields   []string
		expectNullInJSON []string
	}{
		{
			name:             "component ID match with null exact",
			payload:          `{"exact":null,"prefix":"HGX_IRoT_GPU_"}`,
			newResponse:      func() any { return &ComponentIdMatch{} },
			nullableFields:   []string{"exact", "prefix"},
			expectNullInJSON: []string{"exact"},
		},
		{
			name:             "component ID match with null prefix",
			payload:          `{"exact":"VERA_CPU_0","prefix":null}`,
			newResponse:      func() any { return &ComponentIdMatch{} },
			nullableFields:   []string{"exact", "prefix"},
			expectNullInJSON: []string{"prefix"},
		},
		{
			name:             "attestation coverage entry with null mode",
			payload:          `{"hardwareClass":"","exploredEndpoints":2,"coverage":"ClassNotRecorded","mode":null,"attesterSets":[]}`,
			newResponse:      func() any { return &AttestationCoverageEntry{} },
			requiredNonNull:  "coverage",
			nullableFields:   []string{"mode"},
			expectNullInJSON: []string{"mode"},
		},
		{
			name:             "attestation coverage with null anyProfileMode",
			payload:          `{"entries":[],"anyProfileMode":null}`,
			newResponse:      func() any { return &AttestationCoverage{} },
			requiredNonNull:  "entries",
			nullableFields:   []string{"anyProfileMode"},
			expectNullInJSON: []string{"anyProfileMode"},
		},
		{
			name:             "machine attestation trigger with null profileVersion, jobId, and startedAt",
			payload:          `{"machineId":"fm100abc","outcome":"NoProfile","resolvedHardwareClass":"nvidia_gb200","usedAnyFallback":false,"profileVersion":null,"devicesUnderAttestation":0,"jobId":null,"startedAt":null,"attesterIds":[]}`,
			newResponse:      func() any { return &MachineAttestationTrigger{} },
			requiredNonNull:  "outcome",
			nullableFields:   []string{"profileVersion", "jobId", "startedAt"},
			expectNullInJSON: []string{"profileVersion", "jobId", "startedAt"},
		},
		{
			name:             "machine attestation status with null attestationStatus and attesterSelectionStatus",
			payload:          `{"machineId":"fm100abc","attestationStatus":null,"attesterSelectionStatus":null}`,
			newResponse:      func() any { return &MachineAttestationStatus{} },
			requiredNonNull:  "machineId",
			nullableFields:   []string{"attestationStatus", "attesterSelectionStatus"},
			expectNullInJSON: []string{"attestationStatus", "attesterSelectionStatus"},
		},
		{
			name:             "attestation device with null completion and cancellation fields",
			payload:          `{"machineId":"fm100abc","deviceId":"VERA_CPU_0","phase":"PollEvidenceCollection","startedAt":"2026-11-20T10:00:00Z","completedAt":null,"cancellationRequestedAt":null,"cancellationTarget":null}`,
			newResponse:      func() any { return &AttestationDevice{} },
			requiredNonNull:  "deviceId",
			nullableFields:   []string{"completedAt", "cancellationRequestedAt", "cancellationTarget"},
			expectNullInJSON: []string{"completedAt", "cancellationRequestedAt", "cancellationTarget"},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			t.Run("accepts and preserves required nulls", func(t *testing.T) {
				response := tt.newResponse()
				require.NoError(t, json.Unmarshal([]byte(tt.payload), response))
				encoded, err := json.Marshal(response)
				require.NoError(t, err)

				var fields map[string]any
				require.NoError(t, json.Unmarshal(encoded, &fields))
				for _, field := range tt.expectNullInJSON {
					require.Contains(t, fields, field)
					require.Nil(t, fields[field])
				}
			})

			missingFields := append([]string(nil), tt.nullableFields...)
			if tt.requiredNonNull != "" {
				missingFields = append([]string{tt.requiredNonNull}, missingFields...)
			}
			for _, field := range missingFields {
				t.Run("rejects missing "+field, func(t *testing.T) {
					var fields map[string]any
					require.NoError(t, json.Unmarshal([]byte(tt.payload), &fields))
					delete(fields, field)
					encoded, err := json.Marshal(fields)
					require.NoError(t, err)
					require.ErrorContains(t, json.Unmarshal(encoded, tt.newResponse()), "required property "+field)
				})
			}

			if tt.requiredNonNull != "" {
				t.Run("rejects null "+tt.requiredNonNull, func(t *testing.T) {
					var fields map[string]any
					require.NoError(t, json.Unmarshal([]byte(tt.payload), &fields))
					fields[tt.requiredNonNull] = nil
					encoded, err := json.Marshal(fields)
					require.NoError(t, err)
					require.ErrorContains(t, json.Unmarshal(encoded, tt.newResponse()), "required property "+tt.requiredNonNull)
				})
			}
		})
	}
}
