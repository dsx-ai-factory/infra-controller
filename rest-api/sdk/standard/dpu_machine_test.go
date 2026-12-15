// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestDpuMachineUnmarshalJSON(t *testing.T) {
	// "observed_at" is an additive server field absent from OpenAPI.
	const response = `{
		"id": "dpu-1",
		"infrastructureProviderId": "provider-1",
		"siteId": "site-1",
		"hostMachineId": "host-1",
		"dpuAgentVersion": "2026.1",
		"bmcInfo": null,
		"dmiData": {
			"boardName": "",
			"boardSerial": "",
			"boardVersion": "",
			"biosDate": "",
			"biosVersion": "",
			"productName": "",
			"productSerial": "dpu-serial-1",
			"chassisSerial": "",
			"sysVendor": ""
		},
		"interfaces": [],
		"softwareComponents": [],
		"health": {
			"source": "hardware-health",
			"successes": [],
			"alerts": [],
			"observedAt": "2026-01-01T00:00:00Z",
			"observed_at": "2026-01-01T00:00:00Z"
		},
		"labels": {},
		"state": "Ready",
		"dpuNetworkConfig": {
			"asn": 4268052792,
			"dhcpServers": [],
			"tenantHostAsn": 4268052792,
			"vniDevice": "dpu-vni",
			"managedHostConfig": null,
			"managedHostConfigVersion": "v1",
			"useAdminNetwork": true,
			"adminInterface": null,
			"tenantInterfaces": [],
			"instanceNetworkConfigVersion": null,
			"instanceId": null,
			"networkVirtualizationType": null,
			"vpcVni": null,
			"routeServers": [],
			"remoteId": "remote-1",
			"deprecatedDenyPrefixes": [],
			"dpuNetworkPingerType": null,
			"denyPrefixes": [],
			"siteFabricPrefixes": [],
			"vpcIsolationBehavior": "Strict",
			"statefulAclsEnabled": true,
			"enableDhcp": true,
			"hostInterfaceId": null,
			"minDpuFunctioningLinks": null,
			"isPrimaryDpu": true,
			"internetL3Vni": null,
			"datacenterAsn": 64513,
			"anycastSitePrefixes": [],
			"siteGlobalVpcVni": null
		},
		"lastRebooted": null,
		"placementInRack": null,
		"lldpNeighbors": []
	}`

	t.Run("allows additive fields", func(t *testing.T) {
		var machine DpuMachine
		require.NoError(t, json.Unmarshal([]byte(response), &machine))
		require.Equal(t, "dpu-1", machine.Id)
		require.NotNil(t, machine.DmiData.Get())
		require.Equal(t, "dpu-serial-1", machine.DmiData.Get().GetProductSerial())
		require.NotNil(t, machine.Health.Get())
		require.Equal(t, "2026-01-01T00:00:00Z", machine.Health.Get().GetObservedAt())
		require.Equal(t, "Ready", machine.State)
		require.Equal(t, uint32(4268052792), machine.DpuNetworkConfig.Asn)
		require.Equal(t, uint32(4268052792), *machine.DpuNetworkConfig.TenantHostAsn.Get())
		require.Equal(t, "dpu-vni", machine.DpuNetworkConfig.VniDevice)
	})

	t.Run("tolerates omitted schema fields from older servers", func(t *testing.T) {
		withoutState := strings.Replace(response, "\t\t\"state\": \"Ready\",\n", "", 1)

		var machine DpuMachine
		require.NoError(t, json.Unmarshal([]byte(withoutState), &machine))
		require.Empty(t, machine.State)
	})
}
