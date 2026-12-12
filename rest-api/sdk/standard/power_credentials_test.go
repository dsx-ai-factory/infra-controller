// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"encoding/json"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestPowerCredentialRequestJSON(t *testing.T) {
	for _, tc := range []struct {
		name    string
		request any
	}{
		{"single tray", &UpdateTrayPowerStateRequest{}},
		{"batch trays", &BatchUpdateTrayPowerStateRequest{}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			body := `{"siteId":"58fe7a29-58b7-4d61-9b64-e355eaff6024","state":"Cycle","overrideReadinessCheck":true,"deviceCredentialOverrides":{"bmc":{"username":"bmc-operator","password":"bmc-value"},"nvos":{"username":"nvos-operator","password":"nvos-value"}}}`
			require.NoError(t, json.Unmarshal([]byte(body), tc.request))
			got, err := json.Marshal(tc.request)
			require.NoError(t, err)
			require.JSONEq(t, body, string(got))
		})
	}
}

func TestTrayPowerRequestWithSharedFields(t *testing.T) {
	const body = `{"siteId":"58fe7a29-58b7-4d61-9b64-e355eaff6024","state":"Cycle","ruleId":"8bbcd47d-338e-4617-a839-e7dc468be3cb","executionMode":"Strict","overrideReadinessCheck":true}`
	var shared UpdatePowerStateRequest
	require.NoError(t, json.Unmarshal([]byte(body), &shared))
	request := ApiPowerControlTrayRequest{}.UpdatePowerStateRequest(shared)
	got, err := json.Marshal(request.updateTrayPowerStateRequest)
	require.NoError(t, err)
	require.JSONEq(t, body, string(got))
}
