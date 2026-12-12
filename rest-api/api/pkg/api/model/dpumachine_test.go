// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"testing"
	"time"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestAPIGetAllDpuMachineRequest_Validate(t *testing.T) {
	tests := []struct {
		name    string
		siteID  string
		wantErr bool
	}{
		{name: "accepts a UUID Site ID", siteID: "5a0c3f0e-6b0e-4d7c-9a54-1f3b8d1c2e77"},
		{name: "requires a Site ID", wantErr: true},
		{name: "requires a UUID Site ID", siteID: "site-1", wantErr: true},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			req := APIGetAllDpuMachineRequest{SiteID: tt.siteID}
			err := req.Validate()
			if !tt.wantErr {
				assert.NoError(t, err)
				return
			}
			var validationErrs validation.Errors
			require.ErrorAs(t, err, &validationErrs)
			assert.Contains(t, validationErrs, "siteId")
		})
	}
}

func TestAPIGetDpuMachineRequest_Validate(t *testing.T) {
	tests := []struct {
		name    string
		siteID  string
		wantErr bool
	}{
		{name: "accepts a UUID Site ID", siteID: "5a0c3f0e-6b0e-4d7c-9a54-1f3b8d1c2e77"},
		{name: "requires a Site ID", wantErr: true},
		{name: "requires a UUID Site ID", siteID: "site-1", wantErr: true},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			req := APIGetDpuMachineRequest{SiteID: tt.siteID}
			err := req.Validate()
			if !tt.wantErr {
				assert.NoError(t, err)
				return
			}
			var validationErrs validation.Errors
			require.ErrorAs(t, err, &validationErrs)
			assert.Contains(t, validationErrs, "siteId")
		})
	}
}

func TestAPIDpuMachine_FromProto(t *testing.T) {
	const maxUint32 = uint32(1<<32 - 1)

	site := &cdbm.Site{
		ID:                       uuid.New(),
		InfrastructureProviderID: uuid.New(),
		Name:                     "test-site",
		Status:                   "REGISTERED",
	}

	protoDpuMachine := &corev1.DpuMachine{
		Machine: &corev1.Machine{
			Id: &corev1.MachineId{
				Id: "test-machine-id",
			},
			Status: &corev1.MachineStatus{
				LldpNeighbors: []*corev1.InterfaceLldp{
					{
						MacAddress: "02:00:00:00:01:b0",
						Lldp: &corev1.LldpSwitchData{
							Name:            "leaf-switch-01",
							LocalPort:       "p0",
							IpAddress:       []string{"10.0.2.194"},
							IdType:          "mac",
							IdValue:         "02:00:00:00:01:d4",
							RemotePortType:  "ifname",
							RemotePortValue: "swp1",
						},
					},
					nil,
					{
						MacAddress: "02:00:00:00:01:b1",
						Lldp: &corev1.LldpSwitchData{
							Name:      "peer-dpu-01",
							LocalPort: "p1",
							MedInventory: &corev1.LldpMedInventory{
								Serial:       cutil.GetPtr("SN0000000003"),
								Manufacturer: cutil.GetPtr("https://www.mellanox.com"),
								Model:        cutil.GetPtr("BlueField-3 DPU"),
							},
						},
					},
				},
				DpuAgentVersion: cutil.GetPtr("1.0.0"),
				DiscoveryInfo: &corev1.DiscoveryInfo{
					DmiData: &corev1.DmiData{
						BoardName:     "test-board-name",
						BoardSerial:   "test-board-serial",
						BoardVersion:  "test-board-version",
						BiosDate:      "test-bios-date",
						BiosVersion:   "test-bios-version",
						ProductSerial: "test-product-serial",
						ChassisSerial: "test-chassis-serial",
						ProductName:   "test-product-name",
						SysVendor:     "test-sys-vendor",
					},
				},
				Interfaces: []*corev1.MachineInterface{
					{
						Id: &corev1.MachineInterfaceId{
							Value: "test-interface-id",
						},
					},
				},
				Health: &corev1.HealthReport{
					Source:     "test-health-source",
					ObservedAt: timestamppb.New(time.Now()),
					Successes: []*corev1.HealthProbeSuccess{
						{
							Id:     "test-success-id",
							Target: cutil.GetPtr("test-success-target"),
						},
					},
					Alerts: []*corev1.HealthProbeAlert{
						{
							Id:           "test-alert-id",
							Target:       cutil.GetPtr("test-alert-target"),
							InAlertSince: nil,
							Classifications: []string{
								"test-alert-classification",
							},
							Message:       "test-alert-message",
							TenantMessage: nil,
						},
					},
				},
			},
			BmcInfo: &corev1.BmcInfo{ //nolint:staticcheck // Exercise compatibility with Core responses before the BMC split.
				Ip: cutil.GetPtr("10.0.0.1"),
			},
			Inventory: &corev1.MachineComponentInventory{
				Components: []*corev1.MachineInventorySoftwareComponent{
					{
						Name:    "test-software-component",
						Version: "test-software-component-version",
						Url:     "test-software-component-url",
					},
				},
			},
			Metadata: &corev1.Metadata{
				Labels: []*corev1.Label{
					{
						Key:   "env",
						Value: cutil.GetPtr("test"),
					},
				},
			},
		},
		DpuNetworkConfig: &corev1.ManagedHostNetworkConfigResponse{
			Asn:                    maxUint32,
			VpcVni:                 cutil.GetPtr(maxUint32),
			MinDpuFunctioningLinks: cutil.GetPtr(maxUint32),
			InternetL3Vni:          cutil.GetPtr(maxUint32),
			DatacenterAsn:          maxUint32,
			TenantHostAsn:          cutil.GetPtr(maxUint32),
			SiteGlobalVpcVni:       cutil.GetPtr(maxUint32),
			AdminInterface: &corev1.FlatInterfaceConfig{
				VlanId:            maxUint32,
				Vni:               maxUint32,
				VirtualFunctionId: cutil.GetPtr(maxUint32),
				VpcVni:            maxUint32,
				VpcPeerVnis:       []uint32{maxUint32},
				Mtu:               cutil.GetPtr(maxUint32),
			},
		},
	}

	hostMachineID := "test-host-machine-id"
	protoContext := APIDpuMachineProtoContext{
		HostMachineID:            hostMachineID,
		SiteID:                   site.ID,
		InfrastructureProviderID: site.InfrastructureProviderID,
	}
	dpuMachine := APIDpuMachine{}
	dpuMachine.FromProto(protoDpuMachine, protoContext)

	assert.Equal(t, "test-machine-id", dpuMachine.ID)
	// HostMachineID must be the host Machine ID from the context, not the DPU's own ID.
	assert.Equal(t, hostMachineID, dpuMachine.HostMachineID)
	assert.NotEqual(t, dpuMachine.ID, dpuMachine.HostMachineID)
	assert.Equal(t, "1.0.0", dpuMachine.DpuAgentVersion)
	assert.Equal(t, "10.0.0.1", *dpuMachine.BMCInfo.IP)
	assert.Equal(t, "test-board-name", *dpuMachine.DMIData.BoardName)
	assert.Equal(t, "test-board-serial", *dpuMachine.DMIData.BoardSerial)
	assert.Equal(t, "test-board-version", *dpuMachine.DMIData.BoardVersion)
	assert.Equal(t, "test-product-name", *dpuMachine.DMIData.ProductName)
	assert.Equal(t, "test-sys-vendor", *dpuMachine.DMIData.SysVendor)
	require.Len(t, dpuMachine.Interfaces, 1)
	assert.Equal(t, "test-interface-id", dpuMachine.Interfaces[0].ID)
	require.NotNil(t, dpuMachine.Health)
	assert.Equal(t, "test-health-source", dpuMachine.Health.Source)
	assert.Equal(t, maxUint32, dpuMachine.DpuNetworkConfig.Asn)
	assert.Equal(t, maxUint32, *dpuMachine.DpuNetworkConfig.VpcVni)
	assert.Equal(t, maxUint32, *dpuMachine.DpuNetworkConfig.MinDpuFunctioningLinks)
	assert.Equal(t, maxUint32, *dpuMachine.DpuNetworkConfig.InternetL3Vni)
	assert.Equal(t, maxUint32, dpuMachine.DpuNetworkConfig.DatacenterAsn)
	assert.Equal(t, maxUint32, *dpuMachine.DpuNetworkConfig.TenantHostAsn)
	assert.Equal(t, maxUint32, *dpuMachine.DpuNetworkConfig.SiteGlobalVpcVni)
	require.NotNil(t, dpuMachine.DpuNetworkConfig.AdminInterface)
	assert.Equal(t, maxUint32, dpuMachine.DpuNetworkConfig.AdminInterface.VlanID)
	assert.Equal(t, maxUint32, dpuMachine.DpuNetworkConfig.AdminInterface.Vni)
	assert.Equal(t, maxUint32, *dpuMachine.DpuNetworkConfig.AdminInterface.VirtualFunctionID)
	assert.Equal(t, maxUint32, dpuMachine.DpuNetworkConfig.AdminInterface.VpcVni)
	assert.Equal(t, []uint32{maxUint32}, dpuMachine.DpuNetworkConfig.AdminInterface.VpcPeerVnis)
	assert.Equal(t, maxUint32, *dpuMachine.DpuNetworkConfig.AdminInterface.Mtu)

	// LLDP neighbors come from MachineStatus; a nil entry is skipped.
	require.Len(t, dpuMachine.LldpNeighbors, 2)
	assert.Equal(t, "02:00:00:00:01:b0", dpuMachine.LldpNeighbors[0].MacAddress)
	assert.Equal(t, "leaf-switch-01", dpuMachine.LldpNeighbors[0].Name)
	assert.Equal(t, "p0", dpuMachine.LldpNeighbors[0].LocalPort)
	assert.Equal(t, []string{"10.0.2.194"}, dpuMachine.LldpNeighbors[0].IpAddresses)
	assert.Equal(t, "mac", dpuMachine.LldpNeighbors[0].ChassisIdType)
	assert.Equal(t, "02:00:00:00:01:d4", dpuMachine.LldpNeighbors[0].ChassisIdValue)
	assert.Equal(t, "ifname", dpuMachine.LldpNeighbors[0].RemotePortType)
	assert.Equal(t, "swp1", dpuMachine.LldpNeighbors[0].RemotePortValue)
	assert.Nil(t, dpuMachine.LldpNeighbors[0].MedInventory)
	// LLDP-MED inventory is carried through when the neighbor advertises it.
	medNeighbor := dpuMachine.LldpNeighbors[1]
	assert.Equal(t, "peer-dpu-01", medNeighbor.Name)
	assert.Equal(t, []string{}, medNeighbor.IpAddresses)
	require.NotNil(t, medNeighbor.MedInventory)
	assert.Equal(t, cutil.GetPtr("SN0000000003"), medNeighbor.MedInventory.Serial)
	assert.Equal(t, cutil.GetPtr("https://www.mellanox.com"), medNeighbor.MedInventory.Manufacturer)
	assert.Equal(t, cutil.GetPtr("BlueField-3 DPU"), medNeighbor.MedInventory.Model)

	populatedNetworkConfig := proto.Clone(protoDpuMachine.DpuNetworkConfig).(*corev1.ManagedHostNetworkConfigResponse)
	populatedNetworkConfig.DhcpServers = []string{"10.0.0.2"}
	populatedNetworkConfig.TenantInterfaces = []*corev1.FlatInterfaceConfig{
		{
			VlanId: 100,
		},
	}
	populatedNetworkConfig.RouteServers = []string{"10.0.0.3"}
	populatedNetworkConfig.DeprecatedDenyPrefixes = []string{"10.0.1.0/24"}
	populatedNetworkConfig.DenyPrefixes = []string{"10.0.2.0/24"}
	populatedNetworkConfig.SiteFabricPrefixes = []string{"10.0.3.0/24"}
	populatedNetworkConfig.AnycastSitePrefixes = []string{"10.0.4.0/24"}

	tests := []struct {
		name        string
		protoConfig *corev1.ManagedHostNetworkConfigResponse
		check       func(*testing.T, *APIDpuNetworkConfig)
	}{
		{
			name:        "empty collections serialize as arrays",
			protoConfig: protoDpuMachine.DpuNetworkConfig,
			check: func(t *testing.T, networkConfig *APIDpuNetworkConfig) {
				encodedNetworkConfig, err := json.Marshal(networkConfig)
				require.NoError(t, err)

				var networkConfigResponse map[string]interface{}
				err = json.Unmarshal(encodedNetworkConfig, &networkConfigResponse)
				require.NoError(t, err)

				for _, field := range []string{
					"dhcpServers",
					"tenantInterfaces",
					"routeServers",
					"deprecatedDenyPrefixes",
					"denyPrefixes",
					"siteFabricPrefixes",
					"anycastSitePrefixes",
				} {
					assert.Equal(t, []interface{}{}, networkConfigResponse[field])
				}
			},
		},
		{
			name:        "populated collections are preserved",
			protoConfig: populatedNetworkConfig,
			check: func(t *testing.T, networkConfig *APIDpuNetworkConfig) {
				assert.Equal(t, []string{"10.0.0.2"}, networkConfig.DhcpServers)
				require.Len(t, networkConfig.TenantInterfaces, 1)
				assert.Equal(t, uint32(100), networkConfig.TenantInterfaces[0].VlanID)
				assert.Equal(t, []string{"10.0.0.3"}, networkConfig.RouteServers)
				assert.Equal(t, []string{"10.0.1.0/24"}, networkConfig.DeprecatedDenyPrefixes)
				assert.Equal(t, []string{"10.0.2.0/24"}, networkConfig.DenyPrefixes)
				assert.Equal(t, []string{"10.0.3.0/24"}, networkConfig.SiteFabricPrefixes)
				assert.Equal(t, []string{"10.0.4.0/24"}, networkConfig.AnycastSitePrefixes)
			},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			testProtoDpuMachine := proto.Clone(protoDpuMachine).(*corev1.DpuMachine)
			testProtoDpuMachine.DpuNetworkConfig = test.protoConfig
			dpuMachine := APIDpuMachine{}
			dpuMachine.FromProto(testProtoDpuMachine, protoContext)
			test.check(t, dpuMachine.DpuNetworkConfig)
		})
	}

	t.Run("BMC field compatibility", func(t *testing.T) {
		endpoint := &corev1.BmcEndpoint{
			Ip:  cutil.GetPtr("192.0.2.10"),
			Mac: cutil.GetPtr("02:00:00:00:00:10"),
		}
		status := &corev1.MachineStatus{
			BmcStatus: &corev1.BmcStatus{
				Version:         cutil.GetPtr("new-version"),
				FirmwareVersion: cutil.GetPtr("new-firmware"),
			},
		}
		legacy := &corev1.BmcInfo{
			Ip:              cutil.GetPtr("192.0.2.20"),
			Mac:             cutil.GetPtr("02:00:00:00:00:20"),
			Version:         cutil.GetPtr("legacy-version"),
			FirmwareVersion: cutil.GetPtr("legacy-firmware"),
		}
		wantNew := &APIBMCInfo{
			IP:               cutil.GetPtr("192.0.2.10"),
			Mac:              cutil.GetPtr("02:00:00:00:00:10"),
			Version:          cutil.GetPtr("new-version"),
			FirmwareRevision: cutil.GetPtr("new-firmware"),
		}
		wantLegacy := &APIBMCInfo{
			IP:               cutil.GetPtr("192.0.2.20"),
			Mac:              cutil.GetPtr("02:00:00:00:00:20"),
			Version:          cutil.GetPtr("legacy-version"),
			FirmwareRevision: cutil.GetPtr("legacy-firmware"),
		}
		cases := []struct {
			name     string
			endpoint *corev1.BmcEndpoint
			status   *corev1.MachineStatus
			legacy   *corev1.BmcInfo
			want     *APIBMCInfo
		}{
			{
				name:     "split fields without legacy data",
				endpoint: endpoint,
				status:   status,
				want:     wantNew,
			},
			{
				name:     "split fields take precedence over legacy data",
				endpoint: endpoint,
				status:   status,
				legacy:   legacy,
				want:     wantNew,
			},
			{
				name:   "older Core without structured status",
				legacy: legacy,
				want:   wantLegacy,
			},
			{
				name:     "split endpoint with legacy status",
				endpoint: endpoint,
				legacy:   legacy,
				want: &APIBMCInfo{
					IP:               cutil.GetPtr("192.0.2.10"),
					Mac:              cutil.GetPtr("02:00:00:00:00:10"),
					Version:          cutil.GetPtr("legacy-version"),
					FirmwareRevision: cutil.GetPtr("legacy-firmware"),
				},
			},
			{
				name:   "split status with legacy endpoint",
				status: status,
				legacy: legacy,
				want: &APIBMCInfo{
					IP:               cutil.GetPtr("192.0.2.20"),
					Mac:              cutil.GetPtr("02:00:00:00:00:20"),
					Version:          cutil.GetPtr("new-version"),
					FirmwareRevision: cutil.GetPtr("new-firmware"),
				},
			},
			{
				name:     "empty split messages do not revive legacy values",
				endpoint: &corev1.BmcEndpoint{},
				status: &corev1.MachineStatus{
					BmcStatus: &corev1.BmcStatus{},
				},
				legacy: legacy,
				want:   &APIBMCInfo{},
			},
			{
				name: "missing BMC data clears a reused receiver",
			},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				input := &corev1.DpuMachine{
					Machine: &corev1.Machine{
						Bmc:     tc.endpoint,
						Status:  tc.status,
						BmcInfo: tc.legacy, //nolint:staticcheck // Exercise compatibility with Core responses before the BMC split.
					},
				}
				dpu := APIDpuMachine{
					BMCInfo: &APIBMCInfo{
						IP: cutil.GetPtr("192.0.2.99"),
					},
				}
				dpu.FromProto(input, protoContext)
				assert.Equal(t, tc.want, dpu.BMCInfo)
			})
		}
	})
}

func TestAPIDpuMachineFromProtoClearsMissingHealth(t *testing.T) {
	ctx := APIDpuMachineProtoContext{}
	dpu := APIDpuMachine{}
	dpu.FromProto(&corev1.DpuMachine{Machine: &corev1.Machine{
		Status: &corev1.MachineStatus{Health: &corev1.HealthReport{}},
	}}, ctx)
	assert.NotNil(t, dpu.Health)

	dpu.FromProto(&corev1.DpuMachine{Machine: &corev1.Machine{}}, ctx)
	assert.Nil(t, dpu.Health)
}

// TestAPIDpuMachine_FromProto_NilMachine guards against a panic when a
// DpuMachine proto carries no inner Machine (or interfaces with nil IDs):
// the Site worker / workflow could legitimately return such a shape, and the
// handler must surface a clean response rather than crash the process.
func TestAPIDpuMachine_FromProto_NilMachine(t *testing.T) {
	apdCtx := APIDpuMachineProtoContext{
		SiteID:                   uuid.New(),
		InfrastructureProviderID: uuid.New(),
	}

	assert.NotPanics(t, func() {
		apd := APIDpuMachine{}
		apd.FromProto(&corev1.DpuMachine{Machine: nil}, apdCtx)
	})

	assert.NotPanics(t, func() {
		apdi := APIDpuMachineInterface{}
		apdi.FromProto(&corev1.MachineInterface{})
	})
}

func TestAPIDpuMachineInterface_FromProto_InterfaceType(t *testing.T) {
	tests := []struct {
		name          string
		interfaceType *corev1.InterfaceType
		legacyIsBmc   *bool
		want          bool
	}{
		{
			name:          "uses BMC interface type",
			interfaceType: cutil.GetPtr(corev1.InterfaceType_INTERFACE_TYPE_BMC),
			legacyIsBmc:   cutil.GetPtr(false),
			want:          true,
		},
		{
			name:          "uses data interface type",
			interfaceType: cutil.GetPtr(corev1.InterfaceType_INTERFACE_TYPE_DATA),
			legacyIsBmc:   cutil.GetPtr(true),
			want:          false,
		},
		{
			name:        "falls back to legacy BMC field",
			legacyIsBmc: cutil.GetPtr(true),
			want:        true,
		},
		{
			name: "defaults to data interface",
			want: false,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			protoInterface := &corev1.MachineInterface{
				InterfaceType: tt.interfaceType,
				IsBmc:         tt.legacyIsBmc, //nolint:staticcheck // Exercise compatibility with Core responses that predate interface_type.
			}
			apiInterface := APIDpuMachineInterface{}
			apiInterface.FromProto(protoInterface)
			assert.Equal(t, tt.want, apiInterface.IsBmc)
		})
	}
}

func TestNewAPIDpuMachines(t *testing.T) {
	ctx := APIDpuMachineProtoContext{
		HostMachineID:            "test-host-machine-id",
		SiteID:                   uuid.New(),
		InfrastructureProviderID: uuid.New(),
	}

	tests := []struct {
		name  string
		input []*corev1.DpuMachine
		check func(t *testing.T, got []APIDpuMachine)
	}{
		{
			name: "skips nil entries and initializes empty slices",
			input: []*corev1.DpuMachine{
				nil,
				{
					Machine: &corev1.Machine{
						Id:    &corev1.MachineId{Id: "test-dpu-machine-id-1"},
						State: "READY",
					},
				},
				{
					Machine: &corev1.Machine{
						Id:    &corev1.MachineId{Id: "test-dpu-machine-id-2"},
						State: "READY",
					},
				},
			},
			check: func(t *testing.T, got []APIDpuMachine) {
				require.Len(t, got, 2)
				assert.Equal(t, "test-dpu-machine-id-1", got[0].ID)
				assert.Equal(t, "test-dpu-machine-id-2", got[1].ID)
				assert.Equal(t, ctx.HostMachineID, got[0].HostMachineID)
				assert.Equal(t, ctx.SiteID.String(), got[0].SiteID)
				assert.Equal(t, ctx.InfrastructureProviderID.String(), got[0].InfrastructureProviderID)
				require.NotNil(t, got[0].DpuNetworkConfig)
				require.NotNil(t, got[1].DpuNetworkConfig)
				assert.Equal(t, []APIDpuMachineInterface{}, got[0].Interfaces)
				assert.Equal(t, []APIDpuMachineSoftwareComponent{}, got[0].SoftwareComponents)
				assert.Equal(t, []string{}, got[0].DpuNetworkConfig.DhcpServers)
				assert.Equal(t, []APIFlatInterfaceConfig{}, got[0].DpuNetworkConfig.TenantInterfaces)
				assert.Equal(t, []string{}, got[0].DpuNetworkConfig.RouteServers)
				assert.Equal(t, []string{}, got[0].DpuNetworkConfig.DeprecatedDenyPrefixes)
				assert.Equal(t, []string{}, got[0].DpuNetworkConfig.DenyPrefixes)
				assert.Equal(t, []string{}, got[0].DpuNetworkConfig.SiteFabricPrefixes)
				assert.Equal(t, []string{}, got[0].DpuNetworkConfig.AnycastSitePrefixes)
			},
		},
		{
			name:  "nil input slice returns empty slice",
			input: nil,
			check: func(t *testing.T, got []APIDpuMachine) {
				assert.Equal(t, []APIDpuMachine{}, got)
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			tt.check(t, NewAPIDpuMachines(tt.input, ctx))
		})
	}
}

func TestAPIDpuMachine_DpuNetworkConfigJSON(t *testing.T) {
	tests := []struct {
		name   string
		config *APIDpuNetworkConfig
		want   string
	}{
		{name: "unavailable configuration is null", want: `"dpuNetworkConfig":null`},
		{name: "available configuration is an object", config: &APIDpuNetworkConfig{Asn: 65001}, want: `"dpuNetworkConfig":{"asn":65001`},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			encoded, err := json.Marshal(APIDpuMachine{DpuNetworkConfig: tt.config})
			require.NoError(t, err)
			assert.Contains(t, string(encoded), tt.want)
		})
	}
}

func TestAPIDpuMachine_ZeroValueJSON(t *testing.T) {
	encoded, err := json.Marshal(APIDpuMachine{})
	require.NoError(t, err)

	var response map[string]interface{}
	require.NoError(t, json.Unmarshal(encoded, &response))
	assert.Equal(t, map[string]interface{}{
		"id":                       "",
		"infrastructureProviderId": "",
		"siteId":                   "",
		"hostMachineId":            "",
		"dpuAgentVersion":          "",
		"bmcInfo":                  nil,
		"dmiData":                  nil,
		"interfaces":               nil,
		"softwareComponents":       nil,
		"health":                   nil,
		"labels":                   map[string]interface{}{},
		"state":                    "",
		"dpuNetworkConfig":         nil,
		"lastRebooted":             nil,
		"placementInRack":          nil,
		"lldpNeighbors":            nil,
	}, response)
}
