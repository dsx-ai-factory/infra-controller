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

// TestToStandardExpectedMachineUpdateRequest verifies that nil slice/map fields are not
// forwarded to the standard API request, preventing unintended clearing of existing
// attributes on partial updates.
func TestToStandardExpectedMachineUpdateRequest(t *testing.T) {
	serial := "CHASSIS-001"
	mac := "02:00:00:00:00:09"
	nicType := "CX9"
	fixedIP := "192.0.2.9"
	mask, gateway, segment, role, allocation := "255.255.255.0", "192.0.2.1", "HostInband", "Host", "Fixed"
	primary := true
	logicalName := "eth_r0_p0"
	fullMac := "AA:BB:CC:DD:EE:FF"
	fullSerial := "CHASSIS-999"
	sku := "sku-123"
	retain := false
	ignore := "Ignore"
	inherit := "Inherit"

	tests := []struct {
		name  string
		req   ExpectedMachineUpdateRequest
		check func(t *testing.T, req ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest)
	}{
		{
			name: "partial update with only ChassisSerialNumber set leaves FallbackDPUSerialNumbers and Labels nil",
			req: ExpectedMachineUpdateRequest{
				ChassisSerialNumber: &serial,
			},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				assert.True(t, apiReq.HasChassisSerialNumber())
				assert.Nil(t, apiReq.FallbackDPUSerialNumbers,
					"FallbackDPUSerialNumbers must be nil when not set, to avoid clearing existing DPU serial numbers on the server")
				assert.Nil(t, apiReq.Labels,
					"Labels must be nil when not set, to avoid clearing existing labels on the server")
				assert.Nil(t, apiReq.Interfaces,
					"Interfaces must be nil when not set, to avoid clearing existing interfaces on the server")

				body, err := apiReq.ToMap()
				require.NoError(t, err)
				assert.Contains(t, body, "chassisSerialNumber")
				assert.NotContains(t, body, "fallbackDPUSerialNumbers")
				assert.NotContains(t, body, "labels")
				assert.NotContains(t, body, "interfaces")
				assert.NotContains(t, body, "retainBmcCredentials")
			},
		},
		{
			name: "explicit empty interfaces slice is forwarded to clear existing entries",
			req:  ExpectedMachineUpdateRequest{Interfaces: []ExpectedMachineInterface{}},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				require.NotNil(t, apiReq.Interfaces)
				assert.Empty(t, apiReq.Interfaces)
				body, err := apiReq.ToMap()
				require.NoError(t, err)
				assert.Contains(t, body, "interfaces")
			},
		},
		{
			name: "populated interfaces preserve identifiers and optional CX9 data",
			req: ExpectedMachineUpdateRequest{Interfaces: []ExpectedMachineInterface{{
				Identifier: &ExpectedMachineInterfaceIdentifier{MacAddress: &mac},
				MacAddress: &mac,
				NicType:    &nicType,
				FixedIP:    &fixedIP,
				FixedMask:  &mask, FixedGateway: &gateway, Primary: &primary,
				NetworkSegmentType: &segment, Role: &role, IPAllocation: &allocation,
			}, {
				Identifier: &ExpectedMachineInterfaceIdentifier{Astra: &ExpectedMachineInterfaceAstraIdentifier{PhysicalName: "C1-1-L1", LogicalName: &logicalName}},
				NicType:    &nicType,
			}}},
			check: func(t *testing.T, req ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				require.Len(t, apiReq.Interfaces, 2)
				assert.Equal(t, &mac, apiReq.Interfaces[0].Identifier.Get().MacAddress.Get())
				assert.Equal(t, &mac, apiReq.Interfaces[0].MacAddress.Get())
				assert.Equal(t, &nicType, apiReq.Interfaces[0].NicType.Get())
				assert.Equal(t, &fixedIP, apiReq.Interfaces[0].FixedIp.Get())
				astra := apiReq.Interfaces[1].Identifier.Get().Astra.Get()
				require.NotNil(t, astra)
				assert.Equal(t, "C1-1-L1", astra.PhysicalName)
				assert.Equal(t, &logicalName, astra.LogicalName.Get())
				body, err := json.Marshal(apiReq)
				require.NoError(t, err)
				var wire map[string]any
				require.NoError(t, json.Unmarshal(body, &wire))
				wire["id"] = "00000000-0000-0000-0000-000000000001"
				wire["siteId"] = "00000000-0000-0000-0000-000000000002"
				wire["bmcMacAddress"] = "02:00:00:00:00:01"
				wire["chassisSerialNumber"] = "CHASSIS-001"
				wire["fallbackDPUSerialNumbers"] = []string{}
				wire["isDpfEnabled"] = true
				wire["dpuPolicy"] = "Inherit"
				wire["retainBmcCredentials"] = false
				wire["labels"] = map[string]string{}
				wire["created"] = "2026-01-15T12:00:00Z"
				wire["updated"] = "2026-01-15T12:00:00Z"
				for _, field := range []string{"skuId", "machineId", "rackId", "bmcIpAddress", "name", "manufacturer", "model", "description", "serverName", "slotId", "trayIdx", "hostId"} {
					wire[field] = nil
				}
				fullBody, err := json.Marshal(wire)
				require.NoError(t, err)
				var response standard.ExpectedMachine
				require.NoError(t, json.Unmarshal(fullBody, &response))
				assert.Equal(t, req.Interfaces, expectedMachineFromStandard(response).Interfaces)
			},
		},
		{
			name: "partial update with only FallbackDPUSerialNumbers set leaves Labels nil",
			req: ExpectedMachineUpdateRequest{
				FallbackDPUSerialNumbers: []string{"DPU-001", "DPU-002"},
			},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				assert.Equal(t, []string{"DPU-001", "DPU-002"}, apiReq.FallbackDPUSerialNumbers)
				assert.Nil(t, apiReq.Labels)

				body, err := apiReq.ToMap()
				require.NoError(t, err)
				assert.Contains(t, body, "fallbackDPUSerialNumbers")
				assert.NotContains(t, body, "labels")
			},
		},
		{
			name: "explicit empty FallbackDPUSerialNumbers slice is forwarded to clear existing entries",
			req: ExpectedMachineUpdateRequest{
				FallbackDPUSerialNumbers: []string{},
			},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				require.NotNil(t, apiReq.FallbackDPUSerialNumbers,
					"An explicit empty FallbackDPUSerialNumbers slice must be forwarded to clear existing entries")
				assert.Empty(t, apiReq.FallbackDPUSerialNumbers)

				body, err := apiReq.ToMap()
				require.NoError(t, err)
				assert.Contains(t, body, "fallbackDPUSerialNumbers")
			},
		},
		{
			name: "full update sets all provided fields",
			req: ExpectedMachineUpdateRequest{
				BmcMacAddress:            &fullMac,
				ChassisSerialNumber:      &fullSerial,
				FallbackDPUSerialNumbers: []string{"DPU-A"},
				SkuID:                    &sku,
				Labels:                   map[string]string{"site": "dc1"},
				RetainBmcCredentials:     &retain,
			},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				assert.True(t, apiReq.HasBmcMacAddress())
				assert.True(t, apiReq.HasChassisSerialNumber())
				assert.Equal(t, []string{"DPU-A"}, apiReq.FallbackDPUSerialNumbers)
				assert.True(t, apiReq.HasSkuId())
				assert.Equal(t, map[string]string{"site": "dc1"}, apiReq.Labels)

				body, err := apiReq.ToMap()
				require.NoError(t, err)
				assert.Contains(t, body, "bmcMacAddress")
				assert.Contains(t, body, "chassisSerialNumber")
				assert.Contains(t, body, "fallbackDPUSerialNumbers")
				assert.Contains(t, body, "skuId")
				assert.Contains(t, body, "labels")
				assert.Equal(t, &retain, body["retainBmcCredentials"])
			},
		},
		{
			name: "explicit DPU policy is forwarded",
			req:  ExpectedMachineUpdateRequest{DpuPolicy: &ignore},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				body, err := json.Marshal(apiReq)
				require.NoError(t, err)
				require.True(t, apiReq.DpuPolicy.IsSet())
				assert.Equal(t, ignore, *apiReq.DpuPolicy.Get())
				assert.Contains(t, string(body), `"dpuPolicy":"Ignore"`)
			},
		},
		{
			name: "Inherit is forwarded to reset the DPU policy",
			req:  ExpectedMachineUpdateRequest{DpuPolicy: &inherit},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				body, err := json.Marshal(apiReq)
				require.NoError(t, err)
				require.True(t, apiReq.DpuPolicy.IsSet())
				assert.Equal(t, inherit, *apiReq.DpuPolicy.Get())
				assert.Contains(t, string(body), `"dpuPolicy":"Inherit"`)
			},
		},
		{
			name: "omitted DPU policy stays absent",
			req:  ExpectedMachineUpdateRequest{},
			check: func(t *testing.T, _ ExpectedMachineUpdateRequest, apiReq standard.ExpectedMachineUpdateRequest) {
				body, err := json.Marshal(apiReq)
				require.NoError(t, err)
				assert.False(t, apiReq.DpuPolicy.IsSet())
				assert.NotContains(t, string(body), "dpuPolicy")
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			apiReq := toStandardExpectedMachineUpdateRequest(tt.req)
			tt.check(t, tt.req, apiReq)
		})
	}
}

func TestToStandardExpectedMachineCreateRequest(t *testing.T) {
	retain := true
	ignore := "Ignore"
	tests := []struct {
		name     string
		request  ExpectedMachineCreateRequest
		wantBody map[string]any
	}{
		{
			name:     "BMC credential retention is forwarded",
			request:  ExpectedMachineCreateRequest{RetainBmcCredentials: &retain},
			wantBody: map[string]any{"retainBmcCredentials": &retain},
		},
		{
			name:     "DPU policy is forwarded",
			request:  ExpectedMachineCreateRequest{DpuPolicy: &ignore},
			wantBody: map[string]any{"dpuPolicy": &ignore},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			body, err := toStandardExpectedMachineCreateRequest(tt.request, "f97df110-f4de-492e-8849-4a6af68026b0").ToMap()
			require.NoError(t, err)
			for key, want := range tt.wantBody {
				assert.Equal(t, want, body[key])
			}
		})
	}
}

func TestExpectedMachineFromStandard(t *testing.T) {
	tests := []struct {
		name     string
		response standard.ExpectedMachine
		want     ExpectedMachine
	}{
		{
			name:     "BMC credential retention is read",
			response: standard.ExpectedMachine{RetainBmcCredentials: standard.PtrBool(true)},
			want:     ExpectedMachine{RetainBmcCredentials: true},
		},
		{
			name:     "DPU policy is read",
			response: standard.ExpectedMachine{DpuPolicy: standard.PtrString("Ignore")},
			want:     ExpectedMachine{DpuPolicy: "Ignore"},
		},
		{
			name:     "older server omitting DPU policy and BMC credential retention defaults cleanly",
			response: standard.ExpectedMachine{},
			want:     ExpectedMachine{RetainBmcCredentials: false, DpuPolicy: ""},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := expectedMachineFromStandard(tt.response)
			assert.Equal(t, tt.want.RetainBmcCredentials, got.RetainBmcCredentials)
			assert.Equal(t, tt.want.DpuPolicy, got.DpuPolicy)
		})
	}
}
