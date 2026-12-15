// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"encoding/json"
	"fmt"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// TestDpuExtensionServiceDeployment_UnmarshalJSON accepts older service summaries without
// serviceVpcInterfaces and preserves the difference from an empty list reported by a newer server.
func TestDpuExtensionServiceDeployment_UnmarshalJSON(t *testing.T) {
	for _, tc := range []struct {
		name              string
		requirementsField string
		wantRequirements  bool
	}{
		// Earlier servers omit the field, so their nested summaries must remain decodable.
		{name: "older response omits requirements"},
		// A reported empty list must remain distinguishable from an unavailable field.
		{name: "current response reports empty requirements", requirementsField: `,"serviceVpcInterfaces":[]`, wantRequirements: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Only the requirements field's presence changes; the other fields form a valid Pod deployment summary.
			payload := fmt.Sprintf(`{
                "id":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
                "dpuExtensionService":{
                    "id":"96837ae7-fdce-4df0-8282-956a030430ff",
                    "name":"pod-service","serviceType":"KubernetesPod",
                    "deploymentType":"DemandDriven","dpuTarget":null,
                    "latestVersion":"V1-T1761856992374052","status":"Ready"%s
                },
                "version":"V1-T1761856992374052","status":"Running",
                "created":"2026-01-15T12:00:00Z","updated":"2026-01-15T12:00:00Z"
            }`, tc.requirementsField)

			// Decode through the deployment so the summary's compatibility is exercised as a nested response.
			var deployment DpuExtensionServiceDeployment
			err := json.Unmarshal([]byte(payload), &deployment)
			require.NoError(t, err)

			// Preserve the nested service and distinguish omitted requirements from the server's explicit empty list.
			summary := deployment.DpuExtensionService.Get()
			require.NotNil(t, summary)
			assert.Equal(t, "96837ae7-fdce-4df0-8282-956a030430ff", summary.Id)
			assert.Equal(t, tc.wantRequirements, summary.HasServiceVpcInterfaces())
			assert.Empty(t, summary.ServiceVpcInterfaces)
		})
	}
}
