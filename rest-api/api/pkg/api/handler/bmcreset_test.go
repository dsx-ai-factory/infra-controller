// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"net/http"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/encoding/protojson"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// TestResetMachineBMCHandler_Handle preserves Core's device selector and reset
// option while requiring acknowledgement before resetting an assigned machine.
func TestResetMachineBMCHandler_Handle(t *testing.T) {
	acknowledged := true
	cases := []struct {
		name       string
		request    any
		assigned   bool
		wantStatus int
		wantIPMI   bool
	}{
		// Explicit reset options and the selected machine must survive proxy serialization.
		{name: "proxy request", request: model.APIMachineBMCResetRequest{UseIpmiTool: true}, wantStatus: http.StatusAccepted, wantIPMI: true},
		// An omitted request uses Redfish rather than implicitly enabling ipmitool.
		{name: "default reset option", wantStatus: http.StatusAccepted},
		// Tenant assignment requires an acknowledgement before any Core request is sent.
		{name: "assigned machine without acknowledgement", request: model.APIMachineBMCResetRequest{UseIpmiTool: true}, assigned: true, wantStatus: http.StatusBadRequest},
		// Acknowledgement permits the same request without changing its target or reset option.
		{name: "assigned machine with acknowledgement", request: model.APIMachineBMCResetRequest{UseIpmiTool: true, AcknowledgeAttachedInstance: &acknowledged}, assigned: true, wantStatus: http.StatusAccepted, wantIPMI: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			fixture := common.NewTestSetupProviderMachineHandlerFixture(t, &corev1.AdminBmcResetResponse{})
			handler := NewResetMachineBMCHandler(fixture.DBSession, fixture.SiteClientPool, fixture.Config)
			if tc.assigned {
				_, err := cdbm.NewMachineDAO(fixture.DBSession).Update(context.Background(), nil, cdbm.MachineUpdateInput{
					MachineID:  fixture.MachineID,
					IsAssigned: &tc.assigned,
				})
				require.NoError(t, err)
			}

			rec := fixture.Request(t, handler.Handle, http.MethodPatch, "/", tc.request, "")

			require.Equal(t, tc.wantStatus, rec.Code)
			if tc.wantStatus != http.StatusAccepted {
				assert.Empty(t, fixture.ProxiedReq.FullMethod)
				return
			}
			assert.Equal(t, corev1.Forge_AdminBmcReset_FullMethodName, fixture.ProxiedReq.FullMethod)
			assert.Empty(t, fixture.ProxiedReq.EncryptedSecrets)
			var coreReq corev1.AdminBmcResetRequest
			require.NoError(t, protojson.Unmarshal(fixture.ProxiedReq.RequestJSON, &coreReq))
			assert.Equal(t, fixture.MachineID, coreReq.GetDeviceId().GetMachineId().GetId())
			assert.Equal(t, tc.wantIPMI, coreReq.GetUseIpmitool())

			// Core rejects both target fields together; retain only the device selector.
			var requestJSON map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(fixture.ProxiedReq.RequestJSON, &requestJSON))
			assert.NotContains(t, requestJSON, "machineId")
			var response model.APIMessageResponse
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
			assert.Equal(t, "Machine BMC reset request was accepted", response.Message)
			assert.NotContains(t, rec.Body.String(), "password")
		})
	}
}
