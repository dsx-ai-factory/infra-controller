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
	temporalEnums "go.temporal.io/api/enums/v1"
	"go.temporal.io/sdk/temporal"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestUpdateDpuMachinePowerHandler_Handle(t *testing.T) {
	const (
		assignedMessage = "DPU Machine's host Machine is currently in use by an Instance, set acknowledgeAttachedInstance to true to proceed"
		unknownMessage  = "Could not determine whether the DPU Machine's host Machine is in use by an Instance, set acknowledgeAttachedInstance to true to proceed"
		validateMessage = "Error validating DPU Machine power update request data"
		notFoundMessage = "Could not find DPU Machine with specified ID"
	)
	resolveMethods := []string{corev1.Forge_FindMachineIds_FullMethodName, corev1.Forge_FindMachinesByIds_FullMethodName}
	powerMethods := append(append([]string{}, resolveMethods...), corev1.Forge_AdminPowerControl_FullMethodName)

	// dpuAttachedTo returns the Core DPU Machine "dpu-1" attached to hostMachineID;
	// an empty hostMachineID leaves the DPU without a host.
	dpuAttachedTo := func(hostMachineID string) *corev1.Machine {
		machine := &corev1.Machine{Id: &corev1.MachineId{Id: "dpu-1"}, MachineType: corev1.MachineType_DPU}
		if hostMachineID != "" {
			machine.Status = &corev1.MachineStatus{AssociatedHostMachineId: &corev1.MachineId{Id: hostMachineID}}
		}
		return machine
	}
	assignHost := func(t *testing.T, f *dpuMachineHandlerFixture) {
		_, err := cdbm.NewMachineDAO(f.DBSession).Update(context.Background(), nil, cdbm.MachineUpdateInput{
			MachineID:  f.MachineID,
			IsAssigned: cutil.GetPtr(true),
		})
		require.NoError(t, err)
	}
	// bodyWith renders a request body for the fixture Site with the given extra JSON members.
	bodyWith := func(f *dpuMachineHandlerFixture, members string) string {
		return `{"siteId":"` + f.SiteID + `"` + members + `}`
	}

	tests := []struct {
		name string
		// host selects the host Machine ID Core reports for the DPU; nil uses the fixture host Machine.
		host func(*testing.T, *dpuMachineHandlerFixture) string
		// searchMachineIDs overrides the DPU IDs Core lists; nil lists "dpu-1".
		searchMachineIDs []string
		setup            func(*testing.T, *dpuMachineHandlerFixture)
		powerError       error
		target           func(*dpuMachineHandlerFixture) string
		body             func(*dpuMachineHandlerFixture) string
		wantStatus       int
		wantMessage      string
		// wantCoreMessage is the Core status message expected within the proxy's rendering of it.
		wantCoreMessage string
		wantMethods     []string
		wantAction      corev1.AdminPowerControlRequest_SystemPowerControl
	}{
		{
			name:        "proxies the action for a DPU whose host has no Instance",
			body:        func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:  http.StatusAccepted,
			wantMessage: "power control accepted",
			wantMethods: powerMethods,
			wantAction:  corev1.AdminPowerControlRequest_ForceRestart,
		},
		{
			name:        "proxies the action for a DPU that Core reports without a host",
			host:        func(*testing.T, *dpuMachineHandlerFixture) string { return "" },
			body:        func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"On"`) },
			wantStatus:  http.StatusAccepted,
			wantMessage: "power control accepted",
			wantMethods: powerMethods,
			wantAction:  corev1.AdminPowerControlRequest_On,
		},
		{
			name:        "rejects a host with an Instance when unacknowledged",
			setup:       assignHost,
			body:        func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:  http.StatusBadRequest,
			wantMessage: assignedMessage,
			wantMethods: resolveMethods,
		},
		{
			name:  "rejects a host with an Instance when acknowledgement is false",
			setup: assignHost,
			body: func(f *dpuMachineHandlerFixture) string {
				return bodyWith(f, `,"action":"ForceRestart","acknowledgeAttachedInstance":false`)
			},
			wantStatus:  http.StatusBadRequest,
			wantMessage: assignedMessage,
			wantMethods: resolveMethods,
		},
		{
			name:  "proxies the action for a host with an Instance when acknowledged",
			setup: assignHost,
			body: func(f *dpuMachineHandlerFixture) string {
				return bodyWith(f, `,"action":"ACPowercycle","acknowledgeAttachedInstance":true`)
			},
			wantStatus:  http.StatusAccepted,
			wantMessage: "power control accepted",
			wantMethods: powerMethods,
			wantAction:  corev1.AdminPowerControlRequest_ACPowercycle,
		},
		{
			name:        "rejects a host that is not in the Site's Machine inventory when unacknowledged",
			host:        func(*testing.T, *dpuMachineHandlerFixture) string { return "host-not-in-rest" },
			body:        func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:  http.StatusBadRequest,
			wantMessage: unknownMessage,
			wantMethods: resolveMethods,
		},
		{
			name: "rejects a host that the inventory records under another Site when unacknowledged",
			host: func(t *testing.T, f *dpuMachineHandlerFixture) string {
				otherOrg := "other-org"
				otherUser := common.TestBuildUser(t, f.DBSession, "other-starfleet-id", otherOrg, []string{authz.ProviderAdminRole})
				otherProvider := common.TestBuildInfrastructureProvider(t, f.DBSession, "Other Infrastructure Provider", otherOrg, otherUser)
				otherSite := common.TestBuildSite(t, f.DBSession, otherProvider, "Other Site", otherUser)
				otherIT := common.TestBuildInstanceType(t, f.DBSession, "other-instance-type", cutil.GetPtr(otherSite.ID), otherSite, nil, otherUser)
				return common.TestBuildMachine(t, f.DBSession, otherProvider, otherSite, &otherIT.ID, cutil.GetPtr("test-controller-machine-type"), cdbm.MachineStatusReady).ID
			},
			body:        func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:  http.StatusBadRequest,
			wantMessage: unknownMessage,
			wantMethods: resolveMethods,
		},
		{
			name:            "surfaces a Core refusal of the power action",
			powerError:      testMachineCoreFailure(status.Error(codes.FailedPrecondition, "NIC firmware work already owns host host-1")),
			body:            func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:      http.StatusPreconditionFailed,
			wantCoreMessage: "NIC firmware work already owns host host-1",
			wantMethods:     powerMethods,
			wantAction:      corev1.AdminPowerControlRequest_ForceRestart,
		},
		{
			name:        "returns a gateway timeout when the power result is lost",
			powerError:  temporal.NewTimeoutError(temporalEnums.TIMEOUT_TYPE_START_TO_CLOSE, nil),
			body:        func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:  http.StatusGatewayTimeout,
			wantMessage: "Core proxy request timed out",
			wantMethods: powerMethods,
			wantAction:  corev1.AdminPowerControlRequest_ForceRestart,
		},
		{
			name:             "returns not found for an ID Core does not list as a DPU",
			searchMachineIDs: []string{"dpu-2"},
			body:             func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:       http.StatusNotFound,
			wantMessage:      notFoundMessage,
			wantMethods:      resolveMethods[:1],
		},
		{
			name:        "rejects a body without a Site ID",
			body:        func(*dpuMachineHandlerFixture) string { return `{"action":"ForceRestart"}` },
			wantStatus:  http.StatusBadRequest,
			wantMessage: validateMessage,
		},
		{
			name:        "rejects a Site ID supplied as a query parameter",
			target:      func(f *dpuMachineHandlerFixture) string { return "/?siteId=" + f.SiteID },
			body:        func(f *dpuMachineHandlerFixture) string { return bodyWith(f, `,"action":"ForceRestart"`) },
			wantStatus:  http.StatusBadRequest,
			wantMessage: "unknown query parameter specified in request: siteId",
		},
		{
			name:        "rejects a body that is not valid JSON",
			body:        func(*dpuMachineHandlerFixture) string { return `{"siteId":` },
			wantStatus:  http.StatusBadRequest,
			wantMessage: "Failed to parse request data, potentially invalid structure",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newDpuMachineHandlerFixture(t)
			if tt.setup != nil {
				tt.setup(t, fixture)
			}

			// Queue only the Core results the scenario is expected to consume,
			// so an unexpected proxied call fails on the unprepared mock.
			if len(tt.wantMethods) >= 1 {
				searchMachineIDs := tt.searchMachineIDs
				if searchMachineIDs == nil {
					searchMachineIDs = []string{"dpu-1"}
				}
				machineIDs := make([]*corev1.MachineId, 0, len(searchMachineIDs))
				for _, machineID := range searchMachineIDs {
					machineIDs = append(machineIDs, &corev1.MachineId{Id: machineID})
				}
				fixture.expectProxyResponse(t, &corev1.MachineIdList{MachineIds: machineIDs})
			}
			if len(tt.wantMethods) >= 2 {
				hostMachineID := fixture.MachineID
				if tt.host != nil {
					hostMachineID = tt.host(t, fixture)
				}
				fixture.expectProxyResponse(t, &corev1.MachineList{Machines: []*corev1.Machine{dpuAttachedTo(hostMachineID)}})
			}
			if len(tt.wantMethods) >= 3 {
				if tt.powerError != nil {
					fixture.expectProxyError(tt.powerError)
				} else {
					fixture.expectProxyResponse(t, &corev1.AdminPowerControlResponse{Msg: cutil.GetPtr("power control accepted")})
				}
			}

			target := "/"
			if tt.target != nil {
				target = tt.target(fixture)
			}
			handler := NewUpdateDpuMachinePowerHandler(fixture.DBSession, fixture.SiteClientPool)
			rec := fixture.request(t, handler.Handle, http.MethodPatch, target, tt.body(fixture), "dpu-1")

			assert.Equal(t, tt.wantStatus, rec.Code, rec.Body.String())
			require.Equal(t, tt.wantMethods, fixture.proxiedMethods())
			if tt.wantMessage != "" {
				var response model.APIMessageResponse
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.wantMessage, response.Message)
			}
			if tt.wantCoreMessage != "" {
				var response model.APIMessageResponse
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Contains(t, response.Message, tt.wantCoreMessage)
			}
			if len(tt.wantMethods) == len(powerMethods) {
				var powerRequest corev1.AdminPowerControlRequest
				require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[2].RequestJSON, &powerRequest))
				assert.Equal(t, "dpu-1", powerRequest.GetMachineId())
				assert.Equal(t, tt.wantAction, powerRequest.GetAction())
				fixture.assertSharedDeadline(t)
			}
		})
	}
}
