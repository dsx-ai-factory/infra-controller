// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"encoding/json"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestDpuMachineSummary_UnmarshalJSON(t *testing.T) {
	payload := []byte(`{
		"id":"dpu-1",
		"infrastructureProviderId":"00000000-0000-0000-0000-000000000001",
		"siteId":"00000000-0000-0000-0000-000000000002",
		"hostMachineId":"host-1",
		"dpuAgentVersion":"",
		"bmcInfo":null,
		"dmiData":null,
		"interfaces":[],
		"softwareComponents":[],
		"health":null,
		"labels":{},
		"state":"",
		"dpuNetworkConfig":null,
		"lastRebooted":null,
		"placementInRack":null,
		"lldpNeighbors":[]
	}`)

	t.Run("accepts and preserves required nulls and empty collections", func(t *testing.T) {
		var summary DpuMachineSummary
		require.NoError(t, json.Unmarshal(payload, &summary))

		encoded, err := json.Marshal(summary)
		require.NoError(t, err)

		var response map[string]any
		require.NoError(t, json.Unmarshal(encoded, &response))
		for _, field := range []string{
			"bmcInfo",
			"dmiData",
			"health",
			"dpuNetworkConfig",
			"lastRebooted",
			"placementInRack",
		} {
			require.Contains(t, response, field)
			require.Nil(t, response[field])
		}
		require.Equal(t, []any{}, response["interfaces"])
		require.Equal(t, []any{}, response["softwareComponents"])
		require.Equal(t, map[string]any{}, response["labels"])
		require.Equal(t, []any{}, response["lldpNeighbors"])
	})

	t.Run("accepts a missing required nullable field from older servers", func(t *testing.T) {
		var response map[string]any
		require.NoError(t, json.Unmarshal(payload, &response))
		delete(response, "dpuNetworkConfig")

		missingNetworkConfig, err := json.Marshal(response)
		require.NoError(t, err)

		var summary DpuMachineSummary
		require.NoError(t, json.Unmarshal(missingNetworkConfig, &summary))
		require.False(t, summary.DpuNetworkConfig.IsSet())
		require.Nil(t, summary.DpuNetworkConfig.Get())
	})

	t.Run("accepts null collections from older servers", func(t *testing.T) {
		var response map[string]any
		require.NoError(t, json.Unmarshal(payload, &response))
		response["interfaces"] = nil
		response["softwareComponents"] = nil

		olderResponse, err := json.Marshal(response)
		require.NoError(t, err)

		var summary DpuMachineSummary
		require.NoError(t, json.Unmarshal(olderResponse, &summary))
		require.Empty(t, summary.GetInterfaces())
		require.Empty(t, summary.GetSoftwareComponents())
	})

	t.Run("accepts null nested interface and network security group collections from older servers", func(t *testing.T) {
		var response map[string]any
		require.NoError(t, json.Unmarshal(payload, &response))
		response["interfaces"] = []map[string]any{{
			"id":               "iface-1",
			"machineId":        "dpu-1",
			"segmentId":        "seg-1",
			"hostname":         "dpu-1.example.com",
			"primaryInterface": true,
			"macAddress":       "00:11:22:33:44:55",
			"address":          nil,
			"vendor":           nil,
			"created":          nil,
			"lastDhcp":         nil,
			"isBmc":            false,
		}}
		response["dpuNetworkConfig"] = map[string]any{
			"asn":                          uint32(65000),
			"dhcpServers":                  nil,
			"vniDevice":                    "pf0hpf",
			"managedHostConfig":            nil,
			"managedHostConfigVersion":     "V1-1",
			"useAdminNetwork":              false,
			"adminInterface":               nil,
			"instanceNetworkConfigVersion": "V1-1",
			"instanceId":                   nil,
			"networkVirtualizationType":    nil,
			"vpcVni":                       nil,
			"routeServers":                 nil,
			"remoteId":                     "remote-1",
			"deprecatedDenyPrefixes":       nil,
			"dpuNetworkPingerType":         nil,
			"denyPrefixes":                 nil,
			"siteFabricPrefixes":           nil,
			"vpcIsolationBehavior":         "VPC_ISOLATION_INVALID",
			"statefulAclsEnabled":          false,
			"enableDhcp":                   true,
			"hostInterfaceId":              nil,
			"minDpuFunctioningLinks":       nil,
			"isPrimaryDpu":                 true,
			"internetL3Vni":                nil,
			"datacenterAsn":                uint32(65001),
			"anycastSitePrefixes":          nil,
			"tenantHostAsn":                nil,
			"siteGlobalVpcVni":             nil,
			"tenantInterfaces": []map[string]any{{
				"functionType":        "PHYSICAL_FUNCTION",
				"vlanId":              uint32(100),
				"vni":                 uint32(200),
				"gateway":             "10.0.1.1",
				"ip":                  "10.0.1.2",
				"interfacePrefix":     "10.0.1.2/32",
				"virtualFunctionId":   nil,
				"vpcPrefixes":         nil,
				"prefix":              "10.0.1.0/24",
				"fqdn":                "host.example.com",
				"bootUrl":             nil,
				"vpcVni":              uint32(300),
				"sviIp":               nil,
				"tenantVrfLoopbackIp": nil,
				"isL2Segment":         false,
				"vpcPeerPrefixes":     nil,
				"vpcPeerVnis":         nil,
				"mtu":                 nil,
				"networkSecurityGroup": map[string]any{
					"id":      "nsg-1",
					"version": "V1-1",
					"source":  "NSG_SOURCE_VPC",
					"rules": []map[string]any{{
						"rule":        nil,
						"srcPrefixes": nil,
						"dstPrefixes": nil,
					}},
				},
			}},
		}

		olderResponse, err := json.Marshal(response)
		require.NoError(t, err)

		var summary DpuMachineSummary
		require.NoError(t, json.Unmarshal(olderResponse, &summary))
		require.Len(t, summary.GetInterfaces(), 1)
		require.Empty(t, summary.GetInterfaces()[0].GetAddress())
		netCfg := summary.DpuNetworkConfig.Get()
		require.NotNil(t, netCfg)
		require.Len(t, netCfg.GetTenantInterfaces(), 1)
		ti := netCfg.GetTenantInterfaces()[0]
		require.Empty(t, ti.GetVpcPrefixes())
		require.Empty(t, ti.GetVpcPeerPrefixes())
		require.Empty(t, ti.GetVpcPeerVnis())
		nsg := ti.NetworkSecurityGroup.Get()
		require.NotNil(t, nsg)
		require.Len(t, nsg.GetRules(), 1)
		require.Empty(t, nsg.GetRules()[0].GetSrcPrefixes())
		require.Empty(t, nsg.GetRules()[0].GetDstPrefixes())
	})

	t.Run("accepts null labels from older servers", func(t *testing.T) {
		var response map[string]any
		require.NoError(t, json.Unmarshal(payload, &response))
		response["labels"] = nil

		nullLabels, err := json.Marshal(response)
		require.NoError(t, err)

		var summary DpuMachineSummary
		require.NoError(t, json.Unmarshal(nullLabels, &summary))
		require.Empty(t, summary.GetLabels())
	})

	t.Run("accepts a missing required non-nullable field from older servers", func(t *testing.T) {
		var summary DpuMachineSummary
		require.NoError(t, json.Unmarshal([]byte(`{"dpuNetworkConfig":null}`), &summary))
		require.Empty(t, summary.GetId())
		require.True(t, summary.DpuNetworkConfig.IsSet())
		require.Nil(t, summary.DpuNetworkConfig.Get())
	})
}
