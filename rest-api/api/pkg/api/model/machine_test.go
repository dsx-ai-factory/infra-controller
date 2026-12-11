// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package model

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"google.golang.org/protobuf/types/known/durationpb"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model/util"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

func TestMachine_NewAPIMachine(t *testing.T) {
	mID := uuid.NewString()
	stateVersion := "state-version-1"
	stateSetAt := time.Date(2026, 1, 15, 12, 0, 0, 0, time.UTC)

	machineInfo1 := &corev1.MachineInfo{
		Machine: &corev1.Machine{
			Id:           &corev1.MachineId{Id: mID},
			State:        "Ready",
			StateVersion: stateVersion,
			StateSla: &corev1.StateSla{
				Sla:                 durationpb.New(5 * time.Minute),
				TimeInStateAboveSla: false,
			},
			Events: []*corev1.MachineEvent{
				{
					Event:   "Provisioning",
					Version: "older-version",
					Time:    timestamppb.New(stateSetAt.Add(-time.Hour)),
				},
				{
					Event:   "Ready",
					Version: stateVersion,
					Time:    timestamppb.New(stateSetAt),
				},
			},
			Status: &corev1.MachineStatus{
				LldpNeighbors: []*corev1.InterfaceLldp{
					{
						MacAddress: "02:00:00:00:01:b0",
						Lldp: &corev1.LldpSwitchData{
							Name:            "leaf-switch-01",
							Description:     "Cumulus Linux",
							LocalPort:       "enp1s0np0",
							IpAddress:       []string{"10.0.2.194", "fe80::ff:fe00:1d4"},
							IdType:          "mac",
							IdValue:         "02:00:00:00:01:d4",
							RemotePortType:  "ifname",
							RemotePortValue: "swp1",
							MedInventory: &corev1.LldpMedInventory{
								Serial:       cutil.GetPtr("SN0000000002"),
								Manufacturer: cutil.GetPtr("https://www.mellanox.com"),
								Model:        cutil.GetPtr("BlueField-3 DPU"),
							},
						},
					},
					{
						MacAddress: "02:00:00:00:01:b1",
						Lldp: &corev1.LldpSwitchData{
							Name:            "leaf-switch-02",
							LocalPort:       "enp1s0np1",
							IdType:          "mac",
							IdValue:         "02:00:00:00:01:d5",
							RemotePortType:  "ifname",
							RemotePortValue: "swp2",
						},
					},
				},
				DiscoveryInfo: &corev1.DiscoveryInfo{
					NetworkInterfaces: []*corev1.NetworkInterface{
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "0x14e4",
								Device:      "0x165f",
								Path:        "/devices/pci0000:00/0000:00:1c.5/0000:04:00.0/net/eno8303",
								Description: cutil.GetPtr("NetXtreme BCM5720 2-port Gigabit Ethernet PCIe (PowerEdge Rx5xx LOM Board)"),
							},
						},
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "0x14e4",
								Device:      "0x165f",
								Path:        "/devices/pci0000:00/0000:00:1c.5/0000:04:00.1/net/eno8403",
								Description: cutil.GetPtr("NetXtreme BCM5720 2-port Gigabit Ethernet PCIe (PowerEdge Rx5xx LOM Board)"),
							},
						},
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "0x14e4",
								Device:      "0x16d7",
								Path:        "/devices/pci0000:30/0000:30:04.0/0000:31:00.0/net/eno12399np0",
								Description: cutil.GetPtr("BCM57414 NetXtreme-E 10Gb/25Gb RDMA Ethernet Controller"),
							},
						},
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "0x14e4",
								Device:      "0x16d7",
								Path:        "/devices/pci0000:30/0000:30:04.0/0000:31:00.1/net/eno12409np1",
								Description: cutil.GetPtr("BCM57414 NetXtreme-E 10Gb/25Gb RDMA Ethernet Controller"),
							},
						},
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "0x15b3",
								Device:      "0xa2d6",
								Path:        "/devices/pci0000:b0/0000:b0:02.0/0000:b1:00.0/net/enp177s0f0np0",
								NumaNode:    1,
								Description: cutil.GetPtr("MT42822 BlueField-2 integrated ConnectX-6 Dx network controller"),
							},
						},
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "0x15b3",
								Device:      "0xa2d6",
								Path:        "/devices/pci0000:b0/0000:b0:02.0/0000:b1:00.1/net/enp177s0f1np1",
								NumaNode:    1,
								Description: cutil.GetPtr("MT42822 BlueField-2 integrated ConnectX-6 Dx network controller"),
							},
						},
					},
					BlockDevices: []*corev1.BlockDevice{
						{
							Model:    "NO_MODEL",
							Revision: "NO_REVISION",
						},
						{
							Model:    "LOGICAL_VOLUME",
							Revision: "3.53",
							Serial:   "600508b1001cb4d1a278bf3ee7a72228",
						},
						{
							Model:    "Dell Ent NVMe CM6 RI 1.92TB",
							Revision: "2.1.3",
						},
						{
							Model:    "SSDPF2KE016T9L",
							Revision: "2CV1L028",
						},
						{
							Model:      "DELLBOSS_VD",
							Revision:   "MV.R00-0",
							Serial:     "BLOCK-SERIAL-1",
							DeviceType: "disk",
						},
					},
					DmiData: &corev1.DmiData{
						BoardName:     "7Z23CTOLWW",
						BoardVersion:  "06",
						BiosVersion:   "U8E122J-1.51",
						ProductSerial: "J1050ACR",
						BoardSerial:   ".C1KS2CS001G.",
						ChassisSerial: "J1050ACR",
						BiosDate:      "03/30/2023",
						ProductName:   "ThinkSystem SR670 V2",
						SysVendor:     "Lenovo",
					},
					NvmeDevices: []*corev1.NvmeDevice{
						{
							Model:       "Dell Ent NVMe CM6 RI 1.92TB",
							FirmwareRev: "2.1.3",
							Serial:      "NVME-SERIAL-1",
							SizeMb:      cutil.GetPtr(uint32(1831420)),
							PciPath:     cutil.GetPtr("/devices/pci0000:40/0000:40:01.1/0000:41:00.0"),
						},
						{
							Model:       "Dell Ent NVMe CM6 RI 1.92TB",
							FirmwareRev: "2.1.3",
						},
						{
							Model:       "Dell Ent NVMe CM6 RI 1.92TB",
							FirmwareRev: "2.1.3",
						},
					},
					Gpus: []*corev1.Gpu{
						{
							Name:           "NVIDIA H100 PCIe",
							Serial:         "1654422005434",
							DriverVersion:  "530.30.02",
							VbiosVersion:   "96.00.30.00.01",
							InforomVersion: "1010.0200.00.02",
							TotalMemory:    "81559 MiB",
							Frequency:      "1755 MHz",
							PciBusId:       "00000000:17:00.0",
						},
					},
					InfinibandInterfaces: []*corev1.InfinibandInterface{
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "Mellanox Technologies",
								Device:      "MT28908 Family [ConnectX-6]",
								Path:        "/devices/pci0000:c9/0000:c9:02.0/0000:ca:00.0/infiniband/rocep202s0f0",
								NumaNode:    1,
								Description: cutil.GetPtr("MT28908 Family [ConnectX-6]"),
								Slot:        cutil.GetPtr("0000:ca:00.0"),
							},
							Guid: "1070fd0300bd43ac",
						},
						{
							PciProperties: &corev1.PciDeviceProperties{
								Vendor:      "Mellanox Technologies",
								Device:      "MT28908 Family [ConnectX-6]",
								Path:        "/devices/pci0000:c9/0000:c9:02.0/0000:ca:00.1/infiniband/rocep202s0f1",
								NumaNode:    1,
								Description: cutil.GetPtr("MT28908 Family [ConnectX-6]"),
								Slot:        cutil.GetPtr("0000:ca:00.1"),
							},
							Guid: "1070fd0300bd43ad",
						},
					},
				},
				Health: &corev1.HealthReport{
					Source: "aggregate-host-health",
					Successes: []*corev1.HealthProbeSuccess{
						{
							Id:     "BgpDaemonEnabled",
							Target: nil,
						},
						{
							Id:     "BgpStats",
							Target: nil,
						},
						{
							Id:     "ContainerExists",
							Target: nil,
						},
						{
							Id:     "DhcpServer",
							Target: nil,
						},
						{
							Id:     "FileExists",
							Target: cutil.GetPtr("/var/lib/hbn/etc/frr/daemons"),
						},
						{
							Id:     "FileExists",
							Target: cutil.GetPtr("/var/lib/hbn/etc/frr/frr.conf"),
						},
						{
							Id:     "FileExists",
							Target: cutil.GetPtr("/var/lib/hbn/etc/network/interfaces"),
						},
						{
							Id:     "FileExists",
							Target: cutil.GetPtr("/var/lib/hbn/etc/supervisor/conf.d/default-nico-dhcp-server.conf"),
						},
						{
							Id:     "FileExists",
							Target: cutil.GetPtr("/var/lib/hbn/etc/supervisor/conf.d/default-isc-dhcp-relay.conf"),
						},
						{
							Id:     "FileIsValid",
							Target: cutil.GetPtr("etc/frr/daemons"),
						},
						{
							Id:     "FileIsValid",
							Target: cutil.GetPtr("etc/frr/frr.conf"),
						},
						{
							Id:     "FileIsValid",
							Target: cutil.GetPtr("etc/network/interfaces"),
						},
						{
							Id:     "FileIsValid",
							Target: cutil.GetPtr("etc/supervisor/conf.d/default-nico-dhcp-server.conf"),
						},
						{
							Id:     "FileIsValid",
							Target: cutil.GetPtr("etc/supervisor/conf.d/default-isc-dhcp-relay.conf"),
						},
						{
							Id:     "Ifreload",
							Target: nil,
						},
						{
							Id:     "RestrictedMode",
							Target: nil,
						},
						{
							Id:     "ServiceRunning",
							Target: cutil.GetPtr("frr"),
						},
						{
							Id:     "ServiceRunning",
							Target: cutil.GetPtr("nl2doca"),
						},
						{
							Id:     "ServiceRunning",
							Target: cutil.GetPtr("rsyslog"),
						},
						{
							Id:     "SupervisorctlStatus",
							Target: nil,
						},
					},
					Alerts: []*corev1.HealthProbeAlert{
						{
							Id:            "HeartbeatTimeout",
							Target:        cutil.GetPtr("hardware-health"),
							InAlertSince:  nil,
							Message:       "",
							TenantMessage: nil,
							Classifications: []string{
								"PreventAllocations",
								"PreventHostStateChanges",
							},
						},
					},
				},
			},
			BmcInfo: &corev1.BmcInfo{ //nolint:staticcheck // Exercise compatibility with Core responses before the BMC split.
				Ip:  cutil.GetPtr("10.100.1.1"),
				Mac: cutil.GetPtr("00-B0-D0-63-C2-26"),
			},
		},
	}

	dbm := &cdbm.Machine{
		ID:                       mID,
		InfrastructureProviderID: uuid.New(),
		SiteID:                   uuid.New(),
		InstanceTypeID:           cutil.GetPtr(uuid.New()),
		ControllerMachineID:      mID,
		ControllerMachineType:    cutil.GetPtr("someType"),
		HwSkuDeviceType:          cutil.GetPtr("someHwSkuDeviceType"),
		Vendor:                   cutil.GetPtr("someVendor"),
		ProductName:              cutil.GetPtr("someProductName"),
		SerialNumber:             cutil.GetPtr(uuid.NewString()),
		Metadata:                 &cdbm.SiteControllerMachine{Machine: machineInfo1.Machine},
		Health:                   &cdbm.SiteControllerMachineHealth{HealthReport: machineInfo1.Machine.GetStatus().GetHealth()},
		DefaultMacAddress:        cutil.GetPtr("00:00:00:00:00:00"),
		Hostname:                 cutil.GetPtr("test.com"),
		IsInMaintenance:          true,
		IsUsableByTenant:         true,
		MaintenanceMessage:       cutil.GetPtr("Scheduled maintenance"),
		Labels:                   map[string]string{"test": "test"},
		Status:                   cdbm.MachineStatusMaintenance,
		Created:                  cdb.GetCurTime(),
		Updated:                  cdb.GetCurTime(),
	}

	dbmcs := []cdbm.MachineCapability{
		{
			ID:             uuid.New(),
			MachineID:      cutil.GetPtr(dbm.ID),
			InstanceTypeID: cutil.GetPtr(uuid.New()),
			Type:           cdbm.MachineCapabilityTypeCPU,
			Name:           "AMD Opteron Series x10",
			Capacity:       cutil.GetPtr("3.0GHz"),
			Count:          cutil.GetPtr(2),
			Created:        cdb.GetCurTime(),
			Updated:        cdb.GetCurTime(),
		},
		{
			ID:             uuid.New(),
			MachineID:      cutil.GetPtr(dbm.ID),
			InstanceTypeID: cutil.GetPtr(uuid.New()),
			Type:           cdbm.MachineCapabilityTypeMemory,
			Name:           "Corsair Vengeance LPX",
			Capacity:       cutil.GetPtr("128GB"),
			Count:          cutil.GetPtr(2),
			Created:        cdb.GetCurTime(),
			Updated:        cdb.GetCurTime(),
		},
	}
	dbmis := []cdbm.MachineInterface{
		{
			ID:                    uuid.New(),
			MachineID:             uuid.NewString(),
			ControllerInterfaceID: cutil.GetPtr(uuid.New()),
			ControllerSegmentID:   cutil.GetPtr(uuid.New()),
			Hostname:              cutil.GetPtr("test.com"),
			IsPrimary:             true,
			SubnetID:              cutil.GetPtr(uuid.New()),
			MacAddress:            cutil.GetPtr("00:00:00:00:00:00"),
			IPAddresses:           []string{"192.168.0.1, 172.168.0.1"},
			Created:               cdb.GetCurTime(),
			Updated:               cdb.GetCurTime(),
		},
	}
	dbsds := []cdbm.StatusDetail{
		{
			ID:       uuid.New(),
			EntityID: dbm.ID,
			Status:   dbm.Status,
			Created:  cdb.GetCurTime(),
			Updated:  cdb.GetCurTime(),
		},
	}

	dbm.Site = &cdbm.Site{
		ID:                       dbm.SiteID,
		Name:                     "test-site",
		Description:              cutil.GetPtr("Test Description"),
		InfrastructureProviderID: dbm.InfrastructureProviderID,
		Status:                   cdbm.SiteStatusRegistered,
		Created:                  cdb.GetCurTime(),
		Updated:                  cdb.GetCurTime(),
		CreatedBy:                uuid.New(),
	}

	dbm.InstanceType = &cdbm.InstanceType{
		ID:                       uuid.New(),
		Name:                     "test",
		DisplayName:              cutil.GetPtr("Test"),
		Description:              cutil.GetPtr("Test Description"),
		InfrastructureProviderID: dbm.InfrastructureProviderID,
		SiteID:                   &dbm.Site.ID,
		Status:                   cdbm.InstanceTypeStatusReady,
		Created:                  cdb.GetCurTime(),
		Updated:                  cdb.GetCurTime(),
		CreatedBy:                dbm.Site.CreatedBy,
	}

	apimi := NewAPIMachine(dbm, dbmcs, dbmis, dbsds, nil, true, true)
	assert.NotNil(t, apimi)

	assert.Equal(t, apimi.ID, dbm.ID)
	assert.Equal(t, apimi.InfrastructureProviderID, dbm.InfrastructureProviderID.String())
	assert.Equal(t, apimi.SiteID, dbm.SiteID.String())
	assert.Equal(t, *apimi.InstanceTypeID, dbm.InstanceTypeID.String())
	assert.Equal(t, *apimi.ControllerMachineType, *dbm.ControllerMachineType)
	assert.Equal(t, *apimi.Vendor, *dbm.Vendor)
	assert.Equal(t, *apimi.ProductName, *dbm.ProductName)
	assert.Equal(t, *apimi.SerialNumber, *dbm.SerialNumber)

	assert.Equal(t, len(apimi.MachineCapabilities), len(dbmcs))

	assert.NotNil(t, apimi.Site)
	assert.Equal(t, apimi.Site.Name, dbm.Site.Name)

	assert.NotNil(t, apimi.InstanceType)
	assert.Equal(t, apimi.InstanceType.Name, dbm.InstanceType.Name)

	assert.Equal(t, *apimi.Hostname, *dbm.Hostname)
	assert.Equal(t, *apimi.MaintenanceMessage, *dbm.MaintenanceMessage)

	for i, v := range dbmcs {
		assert.Equal(t, apimi.MachineCapabilities[i].Type, v.Type)
	}
	for i, v := range dbmis {
		assert.Equal(t, apimi.MachineInterfaces[i].ID, v.ID.String())
	}
	for i, v := range dbsds {
		assert.Equal(t, apimi.StatusHistory[i].Status, v.Status)
	}

	if apimi.Metadata != nil {
		if apimi.Metadata.BMCInfo != nil {
			assert.Equal(t, *apimi.Metadata.BMCInfo.IP, *machineInfo1.Machine.BmcInfo.Ip)   //nolint:staticcheck // Verify the legacy Core response fixture.
			assert.Equal(t, *apimi.Metadata.BMCInfo.Mac, *machineInfo1.Machine.BmcInfo.Mac) //nolint:staticcheck // Verify the legacy Core response fixture.
		}

		if apimi.Metadata.DMIData != nil {
			assert.Equal(t, *apimi.Metadata.DMIData.BoardName, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.BoardName)
			assert.Equal(t, *apimi.Metadata.DMIData.BoardVersion, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.BoardVersion)
			assert.Equal(t, *apimi.Metadata.DMIData.BiosDate, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.BiosDate)
			assert.Equal(t, *apimi.Metadata.DMIData.BiosVersion, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.BiosVersion)
			assert.Equal(t, *apimi.Metadata.DMIData.ProductSerial, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.ProductSerial)
			assert.Equal(t, *apimi.Metadata.DMIData.BoardSerial, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.BoardSerial)
			assert.Equal(t, *apimi.Metadata.DMIData.ChassisSerial, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.ChassisSerial)
			assert.Equal(t, *apimi.Metadata.DMIData.SysVendor, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().DmiData.SysVendor)
		}

		if apimi.Metadata.GPUs != nil {
			assert.Equal(t, *apimi.Metadata.GPUs[0].Name, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].Name)
			assert.Equal(t, *apimi.Metadata.GPUs[0].Serial, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].Serial)
			assert.Equal(t, *apimi.Metadata.GPUs[0].DriverVersion, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].DriverVersion)
			assert.Equal(t, *apimi.Metadata.GPUs[0].VbiosVersion, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].VbiosVersion)
			assert.Equal(t, *apimi.Metadata.GPUs[0].InforomVersion, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].InforomVersion)
			assert.Equal(t, *apimi.Metadata.GPUs[0].TotalMemory, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].TotalMemory)
			assert.Equal(t, *apimi.Metadata.GPUs[0].Frequency, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].Frequency)
			assert.Equal(t, *apimi.Metadata.GPUs[0].PciBusId, machineInfo1.Machine.GetStatus().GetDiscoveryInfo().Gpus[0].PciBusId)
		}

		// Three NVMe devices, then the DELLBOSS block device; the first NVMe disk carries every field.
		require.Len(t, apimi.Metadata.Disks, 4)
		assert.Equal(t, APIMachineDisk{
			Type:    "nvme",
			Model:   "Dell Ent NVMe CM6 RI 1.92TB",
			Serial:  "NVME-SERIAL-1",
			SizeMb:  cutil.GetPtr(uint32(1831420)),
			PciPath: cutil.GetPtr("/devices/pci0000:40/0000:40:01.1/0000:41:00.0"),
		}, apimi.Metadata.Disks[0])
		assert.Equal(t, APIMachineDisk{Type: "disk", Model: "DELLBOSS_VD", Serial: "BLOCK-SERIAL-1"}, apimi.Metadata.Disks[3])

		if apimi.Metadata.NetworkInterfaces != nil {
			assert.Equal(t, len(apimi.Metadata.NetworkInterfaces), len(machineInfo1.Machine.GetStatus().GetDiscoveryInfo().NetworkInterfaces))
		}

		if apimi.Metadata.InfiniBandInterfaces != nil {
			assert.Equal(t, len(apimi.Metadata.InfiniBandInterfaces), len(machineInfo1.Machine.GetStatus().GetDiscoveryInfo().InfinibandInterfaces))
		}

		require.NotNil(t, apimi.Metadata.LifecycleState)
		assert.Equal(t, machineInfo1.Machine.State, apimi.Metadata.LifecycleState.Value)
		assert.Equal(t, machineInfo1.Machine.StateSla.TimeInStateAboveSla, apimi.Metadata.LifecycleState.IsAboveSLA)
		assert.Equal(t, machineInfo1.Machine.StateSla.Sla.GetSeconds(), apimi.Metadata.LifecycleState.SLASeconds)
		require.NotNil(t, apimi.Metadata.LifecycleState.Updated)
		assert.True(t, stateSetAt.Equal(*apimi.Metadata.LifecycleState.Updated))

		protoNeighbors := machineInfo1.Machine.Status.LldpNeighbors
		require.Len(t, apimi.Metadata.LldpNeighbors, len(protoNeighbors))
		first := apimi.Metadata.LldpNeighbors[0]
		assert.Equal(t, protoNeighbors[0].MacAddress, first.MacAddress)
		assert.Equal(t, protoNeighbors[0].Lldp.Name, first.Name)
		assert.Equal(t, protoNeighbors[0].Lldp.Description, first.Description)
		assert.Equal(t, protoNeighbors[0].Lldp.LocalPort, first.LocalPort)
		assert.Equal(t, protoNeighbors[0].Lldp.IpAddress, first.IpAddresses)
		assert.Equal(t, protoNeighbors[0].Lldp.IdType, first.ChassisIdType)
		assert.Equal(t, protoNeighbors[0].Lldp.IdValue, first.ChassisIdValue)
		assert.Equal(t, protoNeighbors[0].Lldp.RemotePortType, first.RemotePortType)
		assert.Equal(t, protoNeighbors[0].Lldp.RemotePortValue, first.RemotePortValue)
		require.NotNil(t, first.MedInventory)
		assert.Equal(t, protoNeighbors[0].Lldp.MedInventory.Serial, first.MedInventory.Serial)
		assert.Equal(t, protoNeighbors[0].Lldp.MedInventory.Manufacturer, first.MedInventory.Manufacturer)
		assert.Equal(t, protoNeighbors[0].Lldp.MedInventory.Model, first.MedInventory.Model)
		second := apimi.Metadata.LldpNeighbors[1]
		assert.Equal(t, []string{}, second.IpAddresses)
		assert.Nil(t, second.MedInventory)
	}

	if apimi.Health != nil {
		assert.Equal(t, apimi.Health.Source, machineInfo1.Machine.GetStatus().GetHealth().Source)
		if apimi.Health.ObservedAt != nil {
			assert.Equal(t, apimi.Health.ObservedAt, machineInfo1.Machine.GetStatus().GetHealth().ObservedAt)
		}
		assert.Equal(t, len(apimi.Health.Successes), len(machineInfo1.Machine.GetStatus().GetHealth().Successes))
		if apimi.Health.Alerts != nil {
			assert.Equal(t, apimi.Health.Alerts[0].ID, machineInfo1.Machine.GetStatus().GetHealth().Alerts[0].Id)
			if apimi.Health.Alerts[0].Target != nil {
				assert.Equal(t, *apimi.Health.Alerts[0].Target, *machineInfo1.Machine.GetStatus().GetHealth().Alerts[0].Target)
			}
			if apimi.Health.Alerts[0].TenantMessage != nil {
				assert.Equal(t, *apimi.Health.Alerts[0].TenantMessage, *machineInfo1.Machine.GetStatus().GetHealth().Alerts[0].TenantMessage)
			}
			assert.Equal(t, apimi.Health.Alerts[0].Message, machineInfo1.Machine.GetStatus().GetHealth().Alerts[0].Message)
			assert.Equal(t, len(apimi.Health.Alerts[0].Classifications), len(machineInfo1.Machine.GetStatus().GetHealth().Alerts[0].Classifications))
		}
	}

	assert.Equal(t, map[string]string(apimi.Labels), dbm.Labels)
	assert.Equal(t, dbm.HwSkuDeviceType, apimi.HwSkuDeviceType)
	assert.Equal(t, dbm.IsUsableByTenant, apimi.IsUsableByTenant)
	t.Run("assignment observed after Ready machine snapshot", func(t *testing.T) {
		ready := *dbm
		ready.Status = cdbm.MachineStatusReady
		ready.IsAssigned = false
		instance := &cdbm.Instance{ID: uuid.New()}
		response := NewAPIMachine(&ready, dbmcs, dbmis, dbsds, instance, false, true)
		assert.Equal(t, cdbm.MachineStatusInUse, response.Status)
		require.NotNil(t, response.InstanceID)
		assert.Equal(t, instance.ID.String(), *response.InstanceID)
		assert.Equal(t, cdbm.MachineStatusReady, ready.Status)
	})
	t.Run("empty metadata inventories serialize as arrays", func(t *testing.T) {
		machine := *dbm
		machine.Metadata = &cdbm.SiteControllerMachine{
			Machine: &corev1.Machine{
				Status: &corev1.MachineStatus{
					DiscoveryInfo: &corev1.DiscoveryInfo{},
				},
			},
		}

		response := NewAPIMachine(&machine, nil, nil, nil, nil, true, true)
		require.NotNil(t, response.Metadata)

		payload, err := json.Marshal(response.Metadata)
		require.NoError(t, err)

		var fields map[string]json.RawMessage
		require.NoError(t, json.Unmarshal(payload, &fields))
		for _, field := range []string{"gpus", "disks", "networkInterfaces", "infinibandInterfaces"} {
			value, found := fields[field]
			require.True(t, found, "%s must be present", field)
			assert.JSONEq(t, `[]`, string(value))
		}
	})
}

func TestAPIBMCInfo_FromProto(t *testing.T) {
	cases := []struct {
		name    string
		machine *corev1.Machine
		want    APIBMCInfo
	}{
		{
			name: "nil machine clears reused receiver",
		},
		{
			name:    "missing BMC messages clear reused receiver",
			machine: &corev1.Machine{},
		},
		{
			name: "endpoint without status clears old versions",
			machine: &corev1.Machine{
				Bmc: &corev1.BmcEndpoint{
					Ip:  cutil.GetPtr("192.0.2.10"),
					Mac: cutil.GetPtr("02:00:00:00:00:10"),
				},
			},
			want: APIBMCInfo{
				IP:  cutil.GetPtr("192.0.2.10"),
				Mac: cutil.GetPtr("02:00:00:00:00:10"),
			},
		},
		{
			name: "status without endpoint clears old addresses",
			machine: &corev1.Machine{
				Status: &corev1.MachineStatus{
					BmcStatus: &corev1.BmcStatus{
						Version:         cutil.GetPtr("new-version"),
						FirmwareVersion: cutil.GetPtr("new-firmware"),
					},
				},
			},
			want: APIBMCInfo{
				Version:          cutil.GetPtr("new-version"),
				FirmwareRevision: cutil.GetPtr("new-firmware"),
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			info := APIBMCInfo{
				IP:               cutil.GetPtr("192.0.2.99"),
				Mac:              cutil.GetPtr("02:00:00:00:00:99"),
				Version:          cutil.GetPtr("old-version"),
				FirmwareRevision: cutil.GetPtr("old-firmware"),
			}
			info.FromProto(tc.machine)
			assert.Equal(t, tc.want, info)
		})
	}
}

func TestAPIMachineGPUInfo_FromProto(t *testing.T) {
	cases := []struct {
		name    string
		sku     *string
		wantSku string
	}{
		{name: "renders the SKU as reported by the host BMC", sku: cutil.GetPtr("0x6C070000"), wantSku: `"0x6C070000"`},
		{name: "renders null when the SKU is not known", wantSku: `null`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			gpu := APIMachineGPUInfo{}
			gpu.FromProto(&corev1.Gpu{Name: "NVIDIA GB300", Sku: tc.sku})

			response, err := json.Marshal(gpu)
			require.NoError(t, err)

			var fields map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(response, &fields))
			sku, found := fields["sku"]
			require.True(t, found)
			assert.JSONEq(t, tc.wantSku, string(sku))
		})
	}
}

func TestAPIMachineMetadata_FromProto(t *testing.T) {
	cases := []struct {
		name               string
		machine            *corev1.Machine
		wantLifecycleState *APIMachineLifecycleState
		wantGPUSkus        []string
		wantJSON           string
	}{
		{
			name:        "missing machine clears metadata",
			wantGPUSkus: []string{},
			wantJSON: `{
				"dmiData": null,
				"bmcInfo": null,
				"gpus": [],
				"gpuSkus": [],
				"disks": [],
				"networkInterfaces": [],
				"infinibandInterfaces": [],
				"lifecycleState": null,
				"lldpNeighbors": []
			}`,
		},
		{
			name:               "missing BMC data remains null",
			machine:            &corev1.Machine{},
			wantLifecycleState: &APIMachineLifecycleState{},
			wantGPUSkus:        []string{},
			wantJSON: `{
				"dmiData": null,
				"bmcInfo": null,
				"gpus": [],
				"gpuSkus": [],
				"disks": [],
				"networkInterfaces": [],
				"infinibandInterfaces": [],
				"lifecycleState": {
					"value": "",
					"isAboveSLA": false,
					"updated": null,
					"slaSeconds": 0
				},
				"lldpNeighbors": []
			}`,
		},
		{
			name: "GPU SKUs come from the Core status",
			machine: &corev1.Machine{
				Status: &corev1.MachineStatus{GpuSkus: []string{"0x6C070000", "0x6D070000"}},
			},
			wantLifecycleState: &APIMachineLifecycleState{},
			wantGPUSkus:        []string{"0x6C070000", "0x6D070000"},
			wantJSON: `{
				"dmiData": null,
				"bmcInfo": null,
				"gpus": [],
				"gpuSkus": ["0x6C070000", "0x6D070000"],
				"disks": [],
				"networkInterfaces": [],
				"infinibandInterfaces": [],
				"lifecycleState": {
					"value": "",
					"isAboveSLA": false,
					"updated": null,
					"slaSeconds": 0
				},
				"lldpNeighbors": []
			}`,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			metadata := APIMachineMetadata{
				DMIData:              &APIDMIData{},
				BMCInfo:              &APIBMCInfo{},
				GPUs:                 []APIMachineGPUInfo{{}},
				GPUSkus:              []string{"stale"},
				NetworkInterfaces:    []APIMachineNetworkInterface{{}},
				InfiniBandInterfaces: []APIMachineInfiniBandInterface{{}},
				LifecycleState:       &APIMachineLifecycleState{},
				LldpNeighbors:        []APIMachineLldpNeighbor{{}},
			}

			metadata.FromProto(tc.machine)

			assert.Nil(t, metadata.DMIData)
			assert.Nil(t, metadata.BMCInfo)
			assert.NotNil(t, metadata.GPUs)
			assert.Empty(t, metadata.GPUs)
			assert.Equal(t, tc.wantGPUSkus, metadata.GPUSkus)
			assert.NotNil(t, metadata.NetworkInterfaces)
			assert.Empty(t, metadata.NetworkInterfaces)
			assert.NotNil(t, metadata.InfiniBandInterfaces)
			assert.Empty(t, metadata.InfiniBandInterfaces)
			assert.Equal(t, tc.wantLifecycleState, metadata.LifecycleState)
			assert.NotNil(t, metadata.LldpNeighbors)
			assert.Empty(t, metadata.LldpNeighbors)

			payload, err := json.Marshal(metadata)
			require.NoError(t, err)
			assert.JSONEq(t, tc.wantJSON, string(payload))
		})
	}
	t.Run("BMC split fields", func(t *testing.T) {
		cases := []struct {
			name   string
			legacy *corev1.BmcInfo
		}{
			{
				name: "split fields without legacy data",
			},
			{
				name: "split fields override legacy data",
				legacy: &corev1.BmcInfo{
					Ip:              cutil.GetPtr("192.0.2.20"),
					Mac:             cutil.GetPtr("02:00:00:00:00:20"),
					Version:         cutil.GetPtr("legacy-version"),
					FirmwareVersion: cutil.GetPtr("legacy-firmware"),
				},
			},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				machine := &corev1.Machine{
					Bmc: &corev1.BmcEndpoint{
						Ip:  cutil.GetPtr("192.0.2.10"),
						Mac: cutil.GetPtr("02:00:00:00:00:10"),
					},
					Status: &corev1.MachineStatus{
						BmcStatus: &corev1.BmcStatus{
							Version:         cutil.GetPtr("new-version"),
							FirmwareVersion: cutil.GetPtr("new-firmware"),
						},
					},
					BmcInfo: tc.legacy, //nolint:staticcheck // Verify split fields win over the older representation.
				}
				metadata := APIMachineMetadata{}
				metadata.FromProto(machine)
				payload, err := json.Marshal(metadata.BMCInfo)
				require.NoError(t, err)
				assert.JSONEq(t, `{"ip":"192.0.2.10","mac":"02:00:00:00:00:10","version":"new-version","firmwareRevision":"new-firmware"}`, string(payload))
			})
		}
	})
}

// TestMachine_NewAPIMachineLldpNeighborsJSON proves the wire contract of
// metadata.lldpNeighbors: present as [] when the machine has reported no
// neighbors, and absent only when metadata itself is not rendered.
func TestMachine_NewAPIMachineLldpNeighborsJSON(t *testing.T) {
	tests := []struct {
		name            string
		includeMetadata bool
		wantMetadata    bool
	}{
		{name: "renders [] with metadata", includeMetadata: true, wantMetadata: true},
		{name: "omits metadata entirely without includeMetadata", includeMetadata: false, wantMetadata: false},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			apiMachine := NewAPIMachine(
				&cdbm.Machine{Metadata: &cdbm.SiteControllerMachine{Machine: &corev1.Machine{
					Status: &corev1.MachineStatus{},
				}}},
				nil,
				nil,
				nil,
				nil,
				tt.includeMetadata,
				true,
			)

			response, err := json.Marshal(apiMachine)
			require.NoError(t, err)

			var fields map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(response, &fields))
			metadata, found := fields["metadata"]
			require.Equal(t, tt.wantMetadata, found)
			if !tt.wantMetadata {
				return
			}

			var metadataFields map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(metadata, &metadataFields))
			lldpNeighbors, found := metadataFields["lldpNeighbors"]
			require.True(t, found)
			assert.JSONEq(t, `[]`, string(lldpNeighbors))
		})
	}
}

func TestMachine_NewAPIMachineScoutVersion(t *testing.T) {
	statusVersion := "2.6.1"

	tests := []struct {
		name     string
		metadata *cdbm.SiteControllerMachine
		want     *string
	}{
		{
			name: "uses Machine status value",
			metadata: &cdbm.SiteControllerMachine{Machine: &corev1.Machine{
				Status: &corev1.MachineStatus{LastScoutObservedVersion: &statusVersion},
			}},
			want: &statusVersion,
		},
		{
			name:     "returns null when version is unknown",
			metadata: &cdbm.SiteControllerMachine{Machine: &corev1.Machine{}},
			want:     nil,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			apiMachine := NewAPIMachine(
				&cdbm.Machine{Metadata: tt.metadata},
				nil,
				nil,
				nil,
				nil,
				false,
				false,
			)

			assert.Equal(t, tt.want, apiMachine.ScoutVersion)

			response, err := json.Marshal(apiMachine)
			require.NoError(t, err)

			var fields map[string]interface{}
			require.NoError(t, json.Unmarshal(response, &fields))
			assert.NotContains(t, fields, "lastScoutObservedVersion")
			value, found := fields["scoutVersion"]
			require.True(t, found)
			if tt.want == nil {
				assert.Nil(t, value)
			} else {
				assert.Equal(t, *tt.want, value)
			}
		})
	}
}

// TestMachine_DeviceIdJSON proves the wire contract of deviceId on GPU, network
// and InfiniBand metadata entries along the Machine GET path: stored metadata is
// decoded with the same codec as the DB column, rendered with includeMetadata,
// and each deviceId is always present, as null when the Site did not report it.
func TestMachine_DeviceIdJSON(t *testing.T) {
	tests := []struct {
		name    string
		stored  string
		wantGPU string
		wantNIC string
		wantIB  string
	}{
		{
			name: "renders the reported device ids",
			stored: `{"status": {"discoveryInfo": {
				"gpus": [{"name": "NVIDIA H100 PCIe", "pciDeviceId": "0x2331"}],
				"networkInterfaces": [{"macAddress": "02:00:00:00:01:b0", "pciProperties": {"deviceId": "0xa2dc"}}],
				"infinibandInterfaces": [{"guid": "1070fd0300bd43ac", "pciProperties": {"deviceId": "0x101b"}}]
			}}}`,
			wantGPU: `"0x2331"`,
			wantNIC: `"0xa2dc"`,
			wantIB:  `"0x101b"`,
		},
		{
			name: "renders null when not reported",
			stored: `{"status": {"discoveryInfo": {
				"gpus": [{"name": "NVIDIA H100 PCIe"}],
				"networkInterfaces": [{"macAddress": "02:00:00:00:01:b0", "pciProperties": {}}],
				"infinibandInterfaces": [{"guid": "1070fd0300bd43ac", "pciProperties": {}}]
			}}}`,
			wantGPU: `null`,
			wantNIC: `null`,
			wantIB:  `null`,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			stored := &cdbm.SiteControllerMachine{}
			require.NoError(t, stored.UnmarshalJSON([]byte(tc.stored)))

			apim := NewAPIMachine(&cdbm.Machine{Metadata: stored}, nil, nil, nil, nil, true, true)
			encoded, err := json.Marshal(apim)
			require.NoError(t, err)

			var response struct {
				Metadata struct {
					GPUs                 []map[string]json.RawMessage `json:"gpus"`
					NetworkInterfaces    []map[string]json.RawMessage `json:"networkInterfaces"`
					InfiniBandInterfaces []map[string]json.RawMessage `json:"infinibandInterfaces"`
				} `json:"metadata"`
			}
			require.NoError(t, json.Unmarshal(encoded, &response))

			for section, tt := range map[string]struct {
				entries []map[string]json.RawMessage
				want    string
			}{
				"gpus":                 {response.Metadata.GPUs, tc.wantGPU},
				"networkInterfaces":    {response.Metadata.NetworkInterfaces, tc.wantNIC},
				"infinibandInterfaces": {response.Metadata.InfiniBandInterfaces, tc.wantIB},
			} {
				require.Len(t, tt.entries, 1, section)
				deviceId, found := tt.entries[0]["deviceId"]
				require.True(t, found, "%s must render deviceId", section)
				assert.JSONEq(t, tt.want, string(deviceId), section)
			}
		})
	}
}

func TestMachine_NewAPIMachineSummary(t *testing.T) {
	mID := uuid.NewString()
	dbm := &cdbm.Machine{
		ID:                       mID,
		InfrastructureProviderID: uuid.New(),
		SiteID:                   uuid.New(),
		InstanceTypeID:           cutil.GetPtr(uuid.New()),
		ControllerMachineID:      mID,
		ControllerMachineType:    cutil.GetPtr("someType"),
		HwSkuDeviceType:          cutil.GetPtr("someHwSkuDeviceType"),
		Vendor:                   cutil.GetPtr("someVendor"),
		ProductName:              cutil.GetPtr("someProductName"),
		SerialNumber:             cutil.GetPtr(uuid.NewString()),
		Metadata:                 nil,
		DefaultMacAddress:        cutil.GetPtr("00:00:00:00:00:00"),
		IsInMaintenance:          true,
		MaintenanceMessage:       cutil.GetPtr("Scheduled maintenance"),
		Status:                   cdbm.MachineStatusMaintenance,
		Created:                  cdb.GetCurTime(),
		Updated:                  cdb.GetCurTime(),
	}

	apims := NewAPIMachineSummary(dbm)
	assert.NotNil(t, apims)

	assert.Equal(t, dbm.ControllerMachineID, apims.ControllerMachineID)
	assert.Equal(t, dbm.ControllerMachineType, apims.ControllerMachineType)
	assert.Equal(t, dbm.HwSkuDeviceType, apims.HwSkuDeviceType)
	assert.Equal(t, dbm.Vendor, apims.Vendor)
	assert.Equal(t, dbm.ProductName, apims.ProductName)
	assert.Equal(t, *dbm.MaintenanceMessage, *apims.MaintenanceMessage)
	assert.Equal(t, dbm.Status, apims.Status)
}

func TestAPIMachineUpdateRequest_Validate(t *testing.T) {
	type fields struct {
		InstanceTypeID     *string
		ClearInstanceType  *bool
		SetMaintenanceMode *bool
		MaintenanceMessage *string
		Labels             map[string]string
		OnlineRepair       *APIMachineOnlineRepair
		HealthIssue        *APIMachineHealthIssue
	}
	tests := []struct {
		name    string
		fields  fields
		wantErr bool
	}{
		{
			name: "test valid Machine update request with Instance Type ID",
			fields: fields{
				InstanceTypeID: cutil.GetPtr(uuid.NewString()),
			},
			wantErr: false,
		},
		{
			name: "test invalid Machine update request with Instance Type ID",
			fields: fields{
				InstanceTypeID: cutil.GetPtr("1234"),
			},
			wantErr: true,
		},
		{
			name: "test valid Machine update request to clear Instance Type",
			fields: fields{
				ClearInstanceType: cutil.GetPtr(true),
			},
			wantErr: false,
		},
		{
			name: "test invalid Machine update request when both parameters are set",
			fields: fields{
				InstanceTypeID:    cutil.GetPtr(uuid.NewString()),
				ClearInstanceType: cutil.GetPtr(true),
			},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request when clearInstanceType is set to false",
			fields: fields{
				ClearInstanceType: cutil.GetPtr(false),
			},
			wantErr: true,
		},
		{
			name: "test valid Machine update request with maintenance mode enabled and message",
			fields: fields{
				SetMaintenanceMode: cutil.GetPtr(true),
				MaintenanceMessage: cutil.GetPtr("Scheduled maintenance"),
			},
			wantErr: false,
		},
		{
			name: "test invalid Machine update request when too many options are set",
			fields: fields{
				ClearInstanceType:  cutil.GetPtr(true),
				SetMaintenanceMode: cutil.GetPtr(true),
				InstanceTypeID:     cutil.GetPtr("a_uuid"),
			},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request with maintenance mode enabled but no message",
			fields: fields{
				SetMaintenanceMode: cutil.GetPtr(true),
			},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request with maintenance mode enabled but maintenance message is empty",
			fields: fields{
				SetMaintenanceMode: cutil.GetPtr(true),
				MaintenanceMessage: cutil.GetPtr(""),
			},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request with maintenance mode enabled but all whitespace message",
			fields: fields{
				SetMaintenanceMode: cutil.GetPtr(true),
				MaintenanceMessage: cutil.GetPtr("  \t\n "),
			},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request with maintenance message but mode not set",
			fields: fields{
				MaintenanceMessage: cutil.GetPtr("Scheduled maintenance"),
			},
			wantErr: true,
		},
		{
			name: "test valid Machine update request with maintenance mode disabled",
			fields: fields{
				SetMaintenanceMode: cutil.GetPtr(false),
			},
			wantErr: false,
		},
		{
			name:    "test invalid Machine update request when no parameters are set",
			fields:  fields{},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request with maintenance mode enabled but message is less than 5 char",
			fields: fields{
				SetMaintenanceMode: cutil.GetPtr(true),
				MaintenanceMessage: cutil.GetPtr("aa"),
			},
			wantErr: true,
		},
		{
			name: "test valid Machine update request with labels",
			fields: fields{
				Labels: map[string]string{"key": "value"},
			},
		},
		{
			name: "test invalid Machine update request with labels when key is empty",
			fields: fields{
				Labels: map[string]string{"": "value"},
			},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request with labels when key is too long",
			fields: fields{
				Labels: map[string]string{
					util.GenerateRandomString(util.LabelKeyMaxLength+1, util.CharsetAlphaNumeric): "value",
				},
			},
			wantErr: true,
		},
		{
			name: "test invalid Machine update request with labels when value is too long",
			fields: fields{
				Labels: map[string]string{
					"key": util.GenerateRandomString(util.LabelValueMaxLength+1, util.CharsetAlphaNumeric),
				},
			},
			wantErr: true,
		},
		{
			name: "test valid enter online repair request",
			fields: fields{
				OnlineRepair: &APIMachineOnlineRepair{
					Enabled: cutil.GetPtr(true),
					Policy: &APIMachineOnlineRepairPolicy{
						AllowAutoInstanceDeletionOnFailure: cutil.GetPtr(false),
					},
					Acknowledgments: &APIMachineOnlineRepairAcknowledgments{
						AcceptDataCorruptionRisk:   cutil.GetPtr(true),
						AcceptRepairTeamAccess:     cutil.GetPtr(true),
						AcceptInstanceDeletionRisk: cutil.GetPtr(true),
					},
				},
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssueStorage,
					Summary:  cutil.GetPtr("Disk issue"),
					Details:  cutil.GetPtr("logs and ticket refs"),
				},
			},
			wantErr: false,
		},
		{
			name: "test valid enter online repair request with Software issue",
			fields: fields{
				OnlineRepair: &APIMachineOnlineRepair{
					Enabled: cutil.GetPtr(true),
					Policy: &APIMachineOnlineRepairPolicy{
						AllowAutoInstanceDeletionOnFailure: cutil.GetPtr(false),
					},
					Acknowledgments: &APIMachineOnlineRepairAcknowledgments{
						AcceptDataCorruptionRisk:   cutil.GetPtr(true),
						AcceptRepairTeamAccess:     cutil.GetPtr(true),
						AcceptInstanceDeletionRisk: cutil.GetPtr(true),
					},
				},
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssueSoftware,
					Summary:  cutil.GetPtr("Software issue"),
					Details:  cutil.GetPtr("driver service failed"),
				},
			},
			wantErr: false,
		},
		{
			name: "test invalid enter online repair without HealthIssue (APIMachineOnlineRepair.Enabled true requires non-nil HealthIssue)",
			fields: fields{
				OnlineRepair: &APIMachineOnlineRepair{
					Enabled: cutil.GetPtr(true),
				},
				HealthIssue: nil,
			},
			wantErr: true,
		},
		{
			name: "test invalid enter online repair with maintenance also set",
			fields: fields{
				OnlineRepair: &APIMachineOnlineRepair{
					Enabled: cutil.GetPtr(true),
					Policy: &APIMachineOnlineRepairPolicy{
						AllowAutoInstanceDeletionOnFailure: cutil.GetPtr(true),
					},
					Acknowledgments: &APIMachineOnlineRepairAcknowledgments{
						AcceptDataCorruptionRisk:   cutil.GetPtr(true),
						AcceptRepairTeamAccess:     cutil.GetPtr(true),
						AcceptInstanceDeletionRisk: cutil.GetPtr(true),
					},
				},
				SetMaintenanceMode: cutil.GetPtr(true),
				MaintenanceMessage: cutil.GetPtr("needs work"),
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssueOther,
					Summary:  cutil.GetPtr("s"),
					Details:  cutil.GetPtr("d"),
				},
			},
			wantErr: true,
		},
		{
			name: "test valid exit online repair request",
			fields: fields{
				OnlineRepair: &APIMachineOnlineRepair{
					Enabled: cutil.GetPtr(false),
				},
			},
			wantErr: false,
		},
		{
			name: "test invalid HealthIssue without onlineRepair",
			fields: fields{
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssueHardware,
					Summary:  cutil.GetPtr("x"),
					Details:  cutil.GetPtr("y"),
				},
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mur := APIMachineUpdateRequest{
				InstanceTypeID:     tt.fields.InstanceTypeID,
				ClearInstanceType:  tt.fields.ClearInstanceType,
				SetMaintenanceMode: tt.fields.SetMaintenanceMode,
				MaintenanceMessage: tt.fields.MaintenanceMessage,
				Labels:             tt.fields.Labels,
				OnlineRepair:       tt.fields.OnlineRepair,
				HealthIssue:        tt.fields.HealthIssue,
			}
			err := mur.Validate()
			require.Equal(t, tt.wantErr, err != nil, "error: %v", err)
		})
	}
}

func TestAPIMachineUpdateRequest_ToInsertHealthReportProto(t *testing.T) {
	type fields struct {
		HealthIssue *APIMachineHealthIssue
	}
	tests := []struct {
		name         string
		machineID    string
		fields       fields
		wantCategory string
		wantErr      bool
	}{
		{
			name:      "maps Performance health issue to proto payload with PERFORMANCE issue_category",
			machineID: "161c4de4-afb3-4839-a5bd-305f9dea8744",
			fields: fields{
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssuePerformance,
					Summary:  cutil.GetPtr("sustained GPU throttling"),
					Details:  cutil.GetPtr("dcgmi diag logs attached"),
				},
			},
			wantCategory: "PERFORMANCE",
			wantErr:      false,
		},
		{
			name:      "maps Hardware health issue to proto payload with HARDWARE issue_category",
			machineID: "261c4de4-afb3-4839-a5bd-305f9dea87445",
			fields: fields{
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssueHardware,
					Summary:  cutil.GetPtr("NIC link flapping"),
					Details:  cutil.GetPtr("port 1 logs attached"),
				},
			},
			wantCategory: "HARDWARE",
			wantErr:      false,
		},
		{
			name:      "maps Storage health issue to alert payload with STORAGE issue_category",
			machineID: "361c4de4-afb3-4839-a5bd-305f9dea8744",
			fields: fields{
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssueStorage,
					Summary:  cutil.GetPtr("storage subsystem degraded"),
					Details:  cutil.GetPtr("disk SMART errors in slot 2"),
				},
			},
			wantCategory: "STORAGE",
			wantErr:      false,
		},
		{
			name:      "maps Software health issue to alert payload with SOFTWARE issue_category",
			machineID: "461c4de4-afb3-4839-a5bd-305f9dea8744",
			fields: fields{
				HealthIssue: &APIMachineHealthIssue{
					Category: HealthIssueSoftware,
					Summary:  cutil.GetPtr("driver service failed"),
					Details:  cutil.GetPtr("service exited repeatedly"),
				},
			},
			wantCategory: "SOFTWARE",
			wantErr:      false,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mur := APIMachineUpdateRequest{
				HealthIssue: tt.fields.HealthIssue,
			}
			got, err := mur.ToInsertHealthReportRequestProto(tt.machineID)
			require.Equal(t, tt.wantErr, err != nil, "error: %v", err)
			if tt.wantErr {
				return
			}
			require.NotNil(t, got)
			require.NotNil(t, got.MachineId)
			assert.Equal(t, tt.machineID, got.MachineId.Id)
			require.NotNil(t, got.HealthReportEntry)
			assert.Equal(t, corev1.HealthReportApplyMode_Merge, got.HealthReportEntry.Mode)
			require.NotNil(t, got.HealthReportEntry.Report)
			assert.Equal(t, MachineHealthOverrideSourceOnlineRepair, got.HealthReportEntry.Report.Source)

			require.Len(t, got.HealthReportEntry.Report.Alerts, 1)
			alert := got.HealthReportEntry.Report.Alerts[0]
			assert.Equal(t, MachineHealthAlertIDOnlineRepair, alert.Id)
			require.NotNil(t, alert.Target)
			assert.Equal(t, MachineTenantReportedIssueAlertID, *alert.Target)

			mhi := tt.fields.HealthIssue
			require.NotNil(t, mhi)
			require.NotNil(t, alert.TenantMessage)
			assert.Equal(t, "TenantReportedIssue: "+*mhi.Summary, *alert.TenantMessage)
			assert.Equal(t, []string{
				MachineAlertClassificationPreventAllocations,
				MachineAlertClassificationPreventInstanceDeletion,
				MachineAlertClassificationSuppressExternalAlerting,
			}, alert.Classifications)

			var payload struct {
				Details       string `json:"details"`
				IssueCategory string `json:"issue_category"`
				Summary       string `json:"summary"`
			}
			require.NoError(t, json.Unmarshal([]byte(alert.Message), &payload))
			assert.Equal(t, *mhi.Details, payload.Details)
			assert.Equal(t, tt.wantCategory, payload.IssueCategory)
			assert.Equal(t, *mhi.Summary, payload.Summary)
		})
	}
}

func TestAPIMachineUpdateRequest_ToRemoveHealthReportProto(t *testing.T) {
	tests := []struct {
		name       string
		machineID  string
		wantSource string
	}{
		{
			name:       "builds remove request with machine id and request-online-repair source",
			machineID:  "aabbccdd-eeff-0011-2233-445566778899",
			wantSource: MachineHealthOverrideSourceOnlineRepair,
		},
		{
			name:       "builds remove request for another machine id",
			machineID:  "bbccddee-ff00-1122-3344-556677889900",
			wantSource: MachineHealthOverrideSourceOnlineRepair,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mur := APIMachineUpdateRequest{}
			got, err := mur.ToRemoveHealthReportRequestProto(tt.machineID)
			require.NoError(t, err)
			require.NotNil(t, got)
			require.NotNil(t, got.MachineId)
			assert.Equal(t, tt.machineID, got.MachineId.Id)
			assert.Equal(t, tt.wantSource, got.GetSource())
		})
	}
}

func TestAPIMachineDeleteRequest_Validate(t *testing.T) {
	for _, tc := range []struct {
		name      string
		request   APIMachineDeleteRequest
		wantError bool
	}{
		{name: "regular deletion"},
		{name: "Instance Type override requires force", request: APIMachineDeleteRequest{AllowDeleteWithInstanceType: true}, wantError: true},
		{name: "Instance override requires force", request: APIMachineDeleteRequest{AllowDeleteWithInstance: true}, wantError: true},
		{name: "Allocation override requires force", request: APIMachineDeleteRequest{AllowDeleteWithAllocation: true}, wantError: true},
		{name: "force permits independent overrides", request: APIMachineDeleteRequest{Force: true, AllowDeleteWithInstanceType: true, AllowDeleteWithInstance: true, AllowDeleteWithAllocation: true}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := tc.request.Validate()
			if tc.wantError {
				require.ErrorContains(t, err, "requires force=true")
			} else {
				require.NoError(t, err)
			}
		})
	}
}

func TestAPIMachineDeleteRequest_ToProto(t *testing.T) {
	for _, tc := range []struct {
		name         string
		request      APIMachineDeleteRequest
		wantType     bool
		wantInstance bool
	}{
		{name: "force alone grants no override", request: APIMachineDeleteRequest{Force: true}},
		{name: "Instance Type override", request: APIMachineDeleteRequest{Force: true, AllowDeleteWithInstanceType: true}, wantType: true},
		{name: "Instance implies Instance Type despite explicit false", request: APIMachineDeleteRequest{Force: true, AllowDeleteWithInstance: true}, wantType: true, wantInstance: true},
		{name: "Allocation acknowledgment grants no Core override", request: APIMachineDeleteRequest{Force: true, AllowDeleteWithAllocation: true}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := tc.request.ToProto("host-machine")
			require.Equal(t, &corev1.AdminForceDeleteMachineRequest{
				HostQuery:                   "host-machine",
				DeleteInterfaces:            true,
				DeleteBmcInterfaces:         true,
				AllowDeleteWithInstanceType: tc.wantType,
				AllowDeleteWithInstance:     tc.wantInstance,
			}, got)
		})
	}
}

// TestAPIMachineLldpNeighbor_MedInventoryJSON proves the wire contract of
// lldpNeighbors[].medInventory: always rendered, as null when the neighbor does
// not advertise an LLDP-MED inventory.
func TestAPIMachineLldpNeighbor_MedInventoryJSON(t *testing.T) {
	tests := []struct {
		name string
		lldp *corev1.LldpSwitchData
		want string
	}{
		{
			name: "renders null when not advertised",
			lldp: &corev1.LldpSwitchData{Name: "leaf-switch-01"},
			want: `null`,
		},
		{
			name: "renders object when advertised",
			lldp: &corev1.LldpSwitchData{
				Name: "peer-dpu-01",
				MedInventory: &corev1.LldpMedInventory{
					Serial:       cutil.GetPtr("SN0000000002"),
					Manufacturer: cutil.GetPtr("https://www.mellanox.com"),
					Model:        cutil.GetPtr("BlueField-3 DPU"),
				},
			},
			want: `{"serial":"SN0000000002","manufacturer":"https://www.mellanox.com","model":"BlueField-3 DPU"}`,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			neighbor := APIMachineLldpNeighbor{}
			neighbor.FromProto(&corev1.InterfaceLldp{MacAddress: "02:00:00:00:01:b0", Lldp: tt.lldp})

			encoded, err := json.Marshal(neighbor)
			require.NoError(t, err)

			var fields map[string]json.RawMessage
			require.NoError(t, json.Unmarshal(encoded, &fields))
			medInventory, found := fields["medInventory"]
			require.True(t, found)
			assert.JSONEq(t, tt.want, string(medInventory))
		})
	}
}
