// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package standard

import (
	"encoding/json"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestCrossVersionResponse_UnmarshalJSON(t *testing.T) {
	t.Run("v2.0 VPC with legacy status, null labels and omitted post-v2.0 fields", func(t *testing.T) {
		payload := []byte(`{
			"id":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
			"name":"legacy-vpc",
			"description":null,
			"org":"acme",
			"infrastructureProviderId":"e94bcfda-f6cb-42e4-80ec-516811e5abbf",
			"tenantId":"34f5c98e-f430-457b-a812-92637d0c6fd0",
			"siteId":"72771e6a-6f5e-4de4-a5b9-1266c4197811",
			"controllerVpcId":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
			"networkVirtualizationType":"ETHERNET_VIRTUALIZER",
			"vni":12001,
			"networkSecurityGroupId":null,
			"networkSecurityGroupPropagationDetails":null,
			"nvLinkLogicalPartitionId":null,
			"labels":null,
			"status":"Configuring",
			"statusHistory":[],
			"created":"2025-08-24T14:15:22Z",
			"updated":"2025-08-24T14:15:22Z"
		}`)

		var vpc VPC
		err := json.Unmarshal(payload, &vpc)
		require.NoError(t, err)
		assert.Equal(t, VpcStatus("Configuring"), vpc.GetStatus())
		assert.False(t, vpc.GetStatus().IsValid())
		assert.Empty(t, vpc.GetLabels())
		assert.False(t, vpc.HasSlaacEnabled())
		assert.False(t, vpc.HasPowerResourceGroup())
		assert.False(t, vpc.HasRoutingProfileOverrides())
	})

	t.Run("v2.0 Instance with null labels, sshKeyGroupIds and interface ipAddresses", func(t *testing.T) {
		payload := []byte(`{
			"id":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
			"name":"legacy-instance",
			"description":null,
			"tenantId":"34f5c98e-f430-457b-a812-92637d0c6fd0",
			"infrastructureProviderId":"e94bcfda-f6cb-42e4-80ec-516811e5abbf",
			"siteId":"72771e6a-6f5e-4de4-a5b9-1266c4197811",
			"instanceTypeId":"11111111-2222-3333-4444-555555555555",
			"vpcId":"22222222-3333-4444-5555-666666666666",
			"secondaryVpcIds":[],
			"machineId":"fm100ht0001",
			"operatingSystemId":"33333333-4444-5555-6666-777777777777",
			"ipxeScript":null,
			"alwaysBootWithCustomIpxe":false,
			"phoneHomeEnabled":false,
			"userData":null,
			"labels":null,
			"interfaces":[{
				"id":"44444444-5555-6666-7777-888888888888",
				"instanceId":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
				"subnetId":null,
				"vpcPrefixId":"55555555-6666-7777-8888-999999999999",
				"device":null,
				"deviceInstance":null,
				"isPhysical":true,
				"virtualFunctionId":null,
				"macAddress":null,
				"ipAddresses":null,
				"requestedIpAddress":null,
				"status":"Pending",
				"created":"2025-08-24T14:15:22Z",
				"updated":"2025-08-24T14:15:22Z"
			}],
			"infinibandInterfaces":[],
			"nvLinkInterfaces":[],
			"dpuExtensionServiceDeployments":[],
			"sshKeyGroupIds":null,
			"sshKeyGroups":[],
			"networkSecurityGroupId":null,
			"networkSecurityGroupPropagationDetails":null,
			"tpmEkCertificate":null,
			"controllerInstanceId":null,
			"isUpdatePending":false,
			"status":"Provisioning",
			"statusHistory":[],
			"created":"2025-08-24T14:15:22Z",
			"updated":"2025-08-24T14:15:22Z"
		}`)

		var instance Instance
		err := json.Unmarshal(payload, &instance)
		require.NoError(t, err)
		assert.Empty(t, instance.GetLabels())
		assert.Empty(t, instance.GetSshKeyGroupIds())
		assert.False(t, instance.HasPowerProfile())
		assert.False(t, instance.HasSpectrumXAttachments())
		require.Len(t, instance.GetInterfaces(), 1)
		assert.Empty(t, instance.GetInterfaces()[0].GetIpAddresses())
		assert.False(t, instance.GetInterfaces()[0].HasIpPrefixes())
		assert.False(t, instance.GetInterfaces()[0].HasInstanceTenantId())
		assert.False(t, instance.GetInterfaces()[0].HasVpcTenantId())
	})

	t.Run("v2.0 ExpectedMachine with null isDpfEnabled, fallbackDPUSerialNumbers and labels", func(t *testing.T) {
		payload := []byte(`{
			"id":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
			"siteId":"72771e6a-6f5e-4de4-a5b9-1266c4197811",
			"bmcMacAddress":"00:11:22:33:44:55",
			"bmcIpAddress":null,
			"chassisSerialNumber":"SN12345",
			"fallbackDPUSerialNumbers":null,
			"skuId":null,
			"machineId":null,
			"rackId":null,
			"name":null,
			"manufacturer":null,
			"model":null,
			"description":null,
			"slotId":null,
			"trayIdx":null,
			"hostId":null,
			"isDpfEnabled":null,
			"labels":null,
			"created":"2025-08-24T14:15:22Z",
			"updated":"2025-08-24T14:15:22Z"
		}`)

		var em ExpectedMachine
		err := json.Unmarshal(payload, &em)
		require.NoError(t, err)
		assert.True(t, em.IsDpfEnabled.IsSet())
		assert.Nil(t, em.IsDpfEnabled.Get())
		assert.Empty(t, em.GetFallbackDPUSerialNumbers())
		assert.Empty(t, em.GetLabels())
		assert.False(t, em.HasDpuPolicy())
		assert.False(t, em.HasRetainBmcCredentials())
		assert.False(t, em.HasInterfaces())
	})

	t.Run("v2.0 IpBlock omitting managed preserves unset pointer", func(t *testing.T) {
		payload := []byte(`{
			"id":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
			"name":"legacy-block",
			"description":null,
			"siteId":"72771e6a-6f5e-4de4-a5b9-1266c4197811",
			"infrastructureProviderId":"e94bcfda-f6cb-42e4-80ec-516811e5abbf",
			"tenantId":null,
			"routingType":"DatacenterOnly",
			"prefix":"10.0.0.0",
			"prefixLength":16,
			"protocolVersion":"IPv4",
			"fullGrant":false,
			"status":"Ready",
			"statusHistory":[],
			"created":"2025-08-24T14:15:22Z",
			"updated":"2025-08-24T14:15:22Z"
		}`)

		var block IpBlock
		err := json.Unmarshal(payload, &block)
		require.NoError(t, err)
		managed, ok := block.GetManagedOk()
		assert.False(t, ok)
		assert.Nil(t, managed)
	})

	t.Run("v2.0 Rack, MachineMetadata and TaskReportV1Step omitting post-v2.0 fields", func(t *testing.T) {
		var rack Rack
		err := json.Unmarshal([]byte(`{
			"id":"rack-01",
			"name":"Rack 01",
			"manufacturer":"NVIDIA",
			"model":"GB200 NVL72",
			"serialNumber":"SN-RACK-01",
			"description":"Compute rack"
		}`), &rack)
		require.NoError(t, err)
		assert.False(t, rack.HasOperationStatus())
		assert.False(t, rack.HasOperationStatusDetails())
		assert.False(t, rack.HasNvLinkDomainIds())
		assert.False(t, rack.HasTaskStats())
		assert.False(t, rack.HasHealth())

		var metadata MachineMetadata
		err = json.Unmarshal([]byte(`{}`), &metadata)
		require.NoError(t, err)
		assert.False(t, metadata.HasDmiData())
		assert.False(t, metadata.HasBmcInfo())
		assert.False(t, metadata.HasGpus())
		assert.False(t, metadata.HasDisks())
		assert.False(t, metadata.HasNetworkInterfaces())
		assert.False(t, metadata.HasInfinibandInterfaces())
		assert.False(t, metadata.HasLifecycleState())
		assert.False(t, metadata.HasLldpNeighbors())

		var step TaskReportV1Step
		err = json.Unmarshal([]byte(`{"componentType":"Compute","status":"running"}`), &step)
		require.NoError(t, err)
		assert.False(t, step.HasTotalComponents())
		assert.False(t, step.HasSucceededComponents())
		assert.False(t, step.HasFailedComponents())
		assert.False(t, step.HasTargets())
	})

	t.Run("v2.3 ExpectedRackGroup with null site and v2.6 omitting site", func(t *testing.T) {
		var v23Group ExpectedRackGroup
		err := json.Unmarshal([]byte(`{
			"id":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
			"rackGroupId":"nvl5-gp1-jhb01",
			"siteId":"f97df110-f4de-492e-8849-4a6af68026b0",
			"site":null,
			"topology":"gb200_nvl72r1_c2g4",
			"protocol":"NVLINK_V6",
			"racks":[],
			"name":"NVL rack group 1",
			"description":"Production NVL rack group in row A",
			"labels":{},
			"created":"2026-08-24T14:15:22Z",
			"updated":"2026-08-24T14:15:22Z"
		}`), &v23Group)
		require.NoError(t, err)
		site, ok := v23Group.GetSiteOk()
		assert.True(t, ok)
		assert.Nil(t, site)

		var v26Group ExpectedRackGroup
		err = json.Unmarshal([]byte(`{
			"id":"497f6eca-6276-4993-bfeb-53cbbbba6f08",
			"rackGroupId":"nvl5-gp1-jhb01",
			"siteId":"f97df110-f4de-492e-8849-4a6af68026b0",
			"topology":"gb200_nvl72r1_c2g4",
			"protocol":null,
			"racks":[],
			"name":"NVL rack group 1",
			"description":"Production NVL rack group in row A",
			"labels":{},
			"created":"2026-08-24T14:15:22Z",
			"updated":"2026-08-24T14:15:22Z"
		}`), &v26Group)
		require.NoError(t, err)
		site, ok = v26Group.GetSiteOk()
		assert.False(t, ok)
		assert.Nil(t, site)
	})
}

func TestEnum_UnmarshalJSON(t *testing.T) {
	tests := []struct {
		name      string
		payload   string
		wantValue VpcPrefixStatus
		wantValid bool
		wantErr   bool
	}{
		{
			name:      "known enum value",
			payload:   `"Ready"`,
			wantValue: VPCPREFIXSTATUS_READY,
			wantValid: true,
		},
		{
			name:      "unlisted server enum value decodes without error",
			payload:   `"Deleted"`,
			wantValue: VpcPrefixStatus("Deleted"),
			wantValid: false,
		},
		{
			name:    "non-string JSON value still fails decoding",
			payload: `123`,
			wantErr: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var status VpcPrefixStatus
			err := json.Unmarshal([]byte(tt.payload), &status)
			if tt.wantErr {
				require.Error(t, err)
				return
			}
			require.NoError(t, err)
			assert.Equal(t, tt.wantValue, status)
			assert.Equal(t, tt.wantValid, status.IsValid())
		})
	}
}

func TestVpcPrefixUpdateRequest_MarshalJSON(t *testing.T) {
	tests := []struct {
		name  string
		input string
		want  string
	}{
		{name: "null labels are omitted", input: `{"name":"renamed","labels":null}`, want: `{"name":"renamed"}`},
		{name: "empty labels are sent to clear them", input: `{"labels":{}}`, want: `{"labels":{}}`},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			var request VpcPrefixUpdateRequest
			err := json.Unmarshal([]byte(tc.input), &request)
			require.NoError(t, err)

			body, err := json.Marshal(request)
			require.NoError(t, err)
			assert.JSONEq(t, tc.want, string(body))
		})
	}
}

func TestOneOfVariants_UnmarshalJSON(t *testing.T) {
	t.Run("VpcPrefixCreateRequest distinguishes automatic and explicit variants", func(t *testing.T) {
		var autoReq VpcPrefixCreateRequest
		err := json.Unmarshal([]byte(`{"name":"p1","vpcId":"497f6eca-6276-4993-bfeb-53cbbbba6f08","ipBlockId":"72771e6a-6f5e-4de4-a5b9-1266c4197811","prefixLength":24}`), &autoReq)
		require.NoError(t, err)
		require.NotNil(t, autoReq.VpcPrefixAutomaticCreateRequest)
		assert.Nil(t, autoReq.VpcPrefixExplicitCreateRequest)

		var explicitReq VpcPrefixCreateRequest
		err = json.Unmarshal([]byte(`{"name":"p2","vpcId":"497f6eca-6276-4993-bfeb-53cbbbba6f08","ipBlockId":"72771e6a-6f5e-4de4-a5b9-1266c4197811","prefix":"10.0.0.0/24"}`), &explicitReq)
		require.NoError(t, err)
		require.NotNil(t, explicitReq.VpcPrefixExplicitCreateRequest)
		assert.Nil(t, explicitReq.VpcPrefixAutomaticCreateRequest)

		var missingSelector VpcPrefixCreateRequest
		err = json.Unmarshal([]byte(`{"name":"p3","vpcId":"497f6eca-6276-4993-bfeb-53cbbbba6f08"}`), &missingSelector)
		require.Error(t, err)
	})

	t.Run("TenantIdentityConfigCreateOrUpdateRequest distinguishes rotation variants", func(t *testing.T) {
		var withoutRot TenantIdentityConfigCreateOrUpdateRequest
		err := json.Unmarshal([]byte(`{"issuer":"https://issuer.example.com","defaultAudience":"aud","tokenTtlSeconds":300}`), &withoutRot)
		require.NoError(t, err)
		require.NotNil(t, withoutRot.TenantIdentityConfigCreateOrUpdateRequestWithoutKeyRotation)
		assert.Nil(t, withoutRot.TenantIdentityConfigCreateOrUpdateRequestWithKeyRotation)

		var withRot TenantIdentityConfigCreateOrUpdateRequest
		err = json.Unmarshal([]byte(`{"issuer":"https://issuer.example.com","defaultAudience":"aud","tokenTtlSeconds":300,"rotateKey":true,"signingKeyOverlapSeconds":60}`), &withRot)
		require.NoError(t, err)
		require.NotNil(t, withRot.TenantIdentityConfigCreateOrUpdateRequestWithKeyRotation)
		assert.Nil(t, withRot.TenantIdentityConfigCreateOrUpdateRequestWithoutKeyRotation)

		var missingRequired TenantIdentityConfigCreateOrUpdateRequest
		err = json.Unmarshal([]byte(`{"defaultAudience":"aud","tokenTtlSeconds":300}`), &missingRequired)
		require.Error(t, err)
	})

	t.Run("HostFirmwareOrderingEntry accepts future component strings and rejects empty object", func(t *testing.T) {
		var futureComponent HostFirmwareOrderingEntry
		err := json.Unmarshal([]byte(`"FutureComponent"`), &futureComponent)
		require.NoError(t, err)
		require.NotNil(t, futureComponent.HostFirmwareComponentType)
		assert.Equal(t, HostFirmwareComponentType("FutureComponent"), *futureComponent.HostFirmwareComponentType)
		assert.Nil(t, futureComponent.HostFirmwareComponentRef)

		var emptyObj HostFirmwareOrderingEntry
		err = json.Unmarshal([]byte(`{}`), &emptyObj)
		require.Error(t, err)
	})

	t.Run("HostFirmwareOrderingEntry object form tolerates a property added by a newer server", func(t *testing.T) {
		var entry HostFirmwareOrderingEntry
		err := json.Unmarshal([]byte(`{"type":"Drive","driveModel":"ST24000NM005H","futureProperty":1}`), &entry)
		require.NoError(t, err)
		require.NotNil(t, entry.HostFirmwareComponentRef)
		assert.Equal(t, HostFirmwareComponentType("Drive"), entry.HostFirmwareComponentRef.GetType())
		assert.Equal(t, "ST24000NM005H", entry.HostFirmwareComponentRef.GetDriveModel())
		assert.Nil(t, entry.HostFirmwareComponentType)

		var missingRequired HostFirmwareOrderingEntry
		err = json.Unmarshal([]byte(`{"driveModel":"ST24000NM005H","futureProperty":1}`), &missingRequired)
		require.Error(t, err)
	})
}
