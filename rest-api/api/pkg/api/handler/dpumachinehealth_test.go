// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"encoding/json"
	"net/http"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestGetAllDpuMachineHealthReportHandler_Handle(t *testing.T) {
	const (
		validateMessage = "Error validating DPU Machine health report retrieval request data"
		notFoundMessage = "Could not find DPU Machine with specified ID"
	)
	resolveMethods := []string{corev1.Forge_FindMachineIds_FullMethodName, corev1.Forge_FindMachinesByIds_FullMethodName}
	reportMethods := append(append([]string{}, resolveMethods...), corev1.Forge_ListMachineHealthReports_FullMethodName)
	observedAt := time.Date(2026, 6, 24, 12, 0, 0, 0, time.UTC)
	dpuMachine := &corev1.Machine{Id: &corev1.MachineId{Id: "dpu-1"}, MachineType: corev1.MachineType_DPU}

	tests := []struct {
		name string
		// searchMachineIDs overrides the DPU IDs Core lists; nil lists "dpu-1".
		searchMachineIDs []string
		reports          *corev1.ListHealthReportResponse
		reportError      error
		target           func(*dpuMachineHandlerFixture) string
		wantStatus       int
		wantMessage      string
		// wantDataField is a key expected in the error response data.
		wantDataField string
		// wantCoreMessage is the Core status message expected within the proxy's rendering of it.
		wantCoreMessage string
		wantMethods     []string
		wantBody        string
	}{
		{
			name: "returns the per source health reports of the DPU",
			reports: &corev1.ListHealthReportResponse{HealthReportEntries: []*corev1.HealthReportEntry{
				{
					Mode: corev1.HealthReportApplyMode_Merge,
					Report: &corev1.HealthReport{
						Source:     "forge-dpu-agent",
						ObservedAt: timestamppb.New(observedAt),
						Successes:  []*corev1.HealthProbeSuccess{{Id: "DpuDiskUtilizationCheck"}},
						Alerts: []*corev1.HealthProbeAlert{{
							Id:              "BgpPeeringTor",
							Target:          cutil.GetPtr("p0_if"),
							Message:         "Session p0_if is not Established, but in state Idle",
							Classifications: []string{"PreventAllocations"},
						}},
					},
				},
				{
					Mode:   corev1.HealthReportApplyMode_Merge,
					Report: &corev1.HealthReport{Source: "site-explorer"},
				},
			}},
			wantStatus:  http.StatusOK,
			wantMethods: reportMethods,
		},
		{
			name:        "returns an empty list for a DPU without health reports",
			reports:     &corev1.ListHealthReportResponse{},
			wantStatus:  http.StatusOK,
			wantMethods: reportMethods,
			wantBody:    `[]`,
		},
		{
			name:            "surfaces Core not finding the Machine for the health report listing",
			reportError:     testMachineCoreFailure(status.Error(codes.NotFound, "machine dpu-1 not found")),
			wantStatus:      http.StatusNotFound,
			wantCoreMessage: "machine dpu-1 not found",
			wantMethods:     reportMethods,
		},
		{
			name:             "returns not found for an ID Core does not list as a DPU",
			searchMachineIDs: []string{"dpu-2"},
			wantStatus:       http.StatusNotFound,
			wantMessage:      notFoundMessage,
			wantMethods:      resolveMethods[:1],
		},
		{
			name:          "rejects a request without a Site ID under its query name",
			target:        func(*dpuMachineHandlerFixture) string { return "/" },
			wantStatus:    http.StatusBadRequest,
			wantMessage:   validateMessage,
			wantDataField: "siteId",
		},
		{
			name:        "rejects unknown query parameters",
			target:      func(f *dpuMachineHandlerFixture) string { return "/?siteId=" + f.SiteID + "&unknown=true" },
			wantStatus:  http.StatusBadRequest,
			wantMessage: "unknown query parameter specified in request: unknown",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fixture := newDpuMachineHandlerFixture(t)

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
				fixture.expectProxyResponse(t, &corev1.MachineList{Machines: []*corev1.Machine{dpuMachine}})
			}
			if len(tt.wantMethods) >= 3 {
				if tt.reportError != nil {
					fixture.expectProxyError(tt.reportError)
				} else {
					fixture.expectProxyResponse(t, tt.reports)
				}
			}

			target := "/?siteId=" + fixture.SiteID
			if tt.target != nil {
				target = tt.target(fixture)
			}
			handler := NewGetAllDpuMachineHealthReportHandler(fixture.DBSession, fixture.SiteClientPool)
			rec := fixture.request(t, handler.Handle, http.MethodGet, target, "", "dpu-1")

			assert.Equal(t, tt.wantStatus, rec.Code, rec.Body.String())
			require.Equal(t, tt.wantMethods, fixture.proxiedMethods())
			if tt.wantMessage != "" {
				var response model.APIMessageResponse
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Equal(t, tt.wantMessage, response.Message)
			}
			if tt.wantDataField != "" {
				var response struct {
					Data map[string]any `json:"data"`
				}
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Contains(t, response.Data, tt.wantDataField)
			}
			if tt.wantCoreMessage != "" {
				var response model.APIMessageResponse
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
				assert.Contains(t, response.Message, tt.wantCoreMessage)
			}
			if tt.wantBody != "" {
				assert.JSONEq(t, tt.wantBody, rec.Body.String())
			}
			if len(tt.wantMethods) == len(reportMethods) {
				var machineID corev1.MachineId
				require.NoError(t, protojson.Unmarshal(fixture.proxiedReqs[2].RequestJSON, &machineID))
				assert.Equal(t, "dpu-1", machineID.GetId())
				fixture.assertSharedDeadline(t)
			}
			if tt.wantStatus != http.StatusOK || tt.wantBody != "" {
				return
			}

			var response []model.APIMachineHealthReportEntry
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &response))
			require.Len(t, response, 2)
			assert.Equal(t, "forge-dpu-agent", response[0].Source)
			assert.Equal(t, model.MachineHealthReportModeMerge, response[0].Mode)
			require.NotNil(t, response[0].ObservedAt)
			assert.Equal(t, observedAt.Format(time.RFC3339), *response[0].ObservedAt)
			require.Len(t, response[0].Successes, 1)
			assert.Equal(t, "DpuDiskUtilizationCheck", response[0].Successes[0].ID)
			require.Len(t, response[0].Alerts, 1)
			assert.Equal(t, "BgpPeeringTor", response[0].Alerts[0].ID)
			require.NotNil(t, response[0].Alerts[0].Target)
			assert.Equal(t, "p0_if", *response[0].Alerts[0].Target)
			assert.Equal(t, []string{"PreventAllocations"}, response[0].Alerts[0].Classifications)
			assert.Equal(t, "site-explorer", response[1].Source)
			assert.Equal(t, model.MachineHealthReportModeMerge, response[1].Mode)
		})
	}
}
