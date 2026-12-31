// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package instance

import (
	"context"
	"database/sql"
	"fmt"
	"slices"
	"strings"
	"testing"
	"time"

	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	"github.com/prometheus/client_golang/prometheus"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/google/uuid"

	"github.com/NVIDIA/infra-controller/rest-api/workflow/internal/config"
	cwm "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/metrics"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"

	"os"

	"go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
)

// testTemporalSiteClientPool Building site client pool
// TODO commonize this
func testTemporalSiteClientPool(t *testing.T) *sc.ClientPool {
	keyPath, certPath := config.SetupTestCerts(t)
	defer os.Remove(keyPath)
	defer os.Remove(certPath)

	cfg := config.NewConfig()
	cfg.SetTemporalCertPath(certPath)
	cfg.SetTemporalKeyPath(keyPath)
	cfg.SetTemporalCaPath(certPath)

	tcfg, err := cfg.GetTemporalConfig()
	assert.NoError(t, err)

	tSiteClientPool := sc.NewClientPool(tcfg)
	return tSiteClientPool
}

func TestResolvedVpcPrefixIDs(t *testing.T) {
	ipv4 := &corev1.VpcPrefixId{Value: uuid.NewString()}
	ipv6 := &corev1.VpcPrefixId{Value: uuid.NewString()}

	tests := []struct {
		name          string
		prefixes      *corev1.InstanceInterfaceResolvedVpcPrefixes
		wantPrimary   *corev1.VpcPrefixId
		wantSecondary *corev1.VpcPrefixId
	}{
		{name: "unresolved", prefixes: nil},
		{
			name: "IPv4-only uses IPv4",
			prefixes: &corev1.InstanceInterfaceResolvedVpcPrefixes{
				Ipv4VpcPrefixId: ipv4,
			},
			wantPrimary: ipv4,
		},
		{
			name: "IPv6-only uses IPv6",
			prefixes: &corev1.InstanceInterfaceResolvedVpcPrefixes{
				Ipv6VpcPrefixId: ipv6,
			},
			wantPrimary: ipv6,
		},
		{
			name: "dual-stack keeps IPv4 primary",
			prefixes: &corev1.InstanceInterfaceResolvedVpcPrefixes{
				Ipv4VpcPrefixId: ipv4,
				Ipv6VpcPrefixId: ipv6,
			},
			wantPrimary:   ipv4,
			wantSecondary: ipv6,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			primary, secondary := resolvedVpcPrefixIDs(tt.prefixes)
			assert.Equal(t, tt.wantPrimary, primary)
			assert.Equal(t, tt.wantSecondary, secondary)
		})
	}
}

func TestDpuExtensionServiceDeploymentStatusFromSite(t *testing.T) {
	tests := []struct {
		name            string
		status          corev1.DpuExtensionServiceDeploymentStatus
		wantStatus      string
		wantRecoverable bool
	}{
		{
			name:            "Pending",
			status:          corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_PENDING,
			wantStatus:      cdbm.DpuExtensionServiceDeploymentStatusPending,
			wantRecoverable: true,
		},
		{
			name:            "Running",
			status:          corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_RUNNING,
			wantStatus:      cdbm.DpuExtensionServiceDeploymentStatusRunning,
			wantRecoverable: true,
		},
		{
			name:       "Terminating",
			status:     corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_TERMINATING,
			wantStatus: cdbm.DpuExtensionServiceDeploymentStatusTerminating,
		},
		{
			name:       "Terminated",
			status:     corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_TERMINATED,
			wantStatus: cdbm.DpuExtensionServiceDeploymentStatusTerminating,
		},
		{
			name:            "Error",
			status:          corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_ERROR,
			wantStatus:      cdbm.DpuExtensionServiceDeploymentStatusError,
			wantRecoverable: true,
		},
		{
			name:            "Failed",
			status:          corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_FAILED,
			wantStatus:      cdbm.DpuExtensionServiceDeploymentStatusFailed,
			wantRecoverable: true,
		},
		{
			name:   "Unknown",
			status: corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_UNKNOWN,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			status, recoverable := dpuExtensionServiceDeploymentStatusFromSite(tc.status)
			assert.Equal(t, tc.wantStatus, status)
			assert.Equal(t, tc.wantRecoverable, recoverable)
		})
	}
}

func TestGetDevicelessInterfaceKey(t *testing.T) {
	prefixID := uuid.NewString()
	tests := []struct {
		name              string
		isPhysical        bool
		virtualFunctionID *int
		want              string
	}{
		{
			name:       "physical function",
			isPhysical: true,
			want:       prefixID + "-physical",
		},
		{
			name: "legacy virtual function without ID",
			want: prefixID + "-virtual",
		},
		{
			name:              "virtual function zero",
			virtualFunctionID: cutil.GetPtr(0),
			want:              prefixID + "-virtual-0",
		},
		{
			name:              "virtual function fifteen",
			virtualFunctionID: cutil.GetPtr(15),
			want:              prefixID + "-virtual-15",
		},
	}

	keys := make(map[string]bool, len(tests))
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			got := getDevicelessInterfaceKey(prefixID, test.isPhysical, test.virtualFunctionID)

			assert.Equal(t, test.want, got)
			assert.False(t, keys[got], "reconciliation keys must be unique for a shared VPC prefix")
			keys[got] = true
		})
	}
}

// TestManageInstance_UpdateInstancesInDBVpcSelectionInventory verifies that
// inventory caches and authoritatively clears Core-resolved prefixes while
// preserving the VPC selection intent used for prefix accounting.
func TestManageInstance_UpdateInstancesInDBVpcSelectionInventory(t *testing.T) {
	ctx := context.Background()
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-vpc-selection-provider"
	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, []string{"FORGE_PROVIDER_ADMIN"})
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-vpc-selection-ip", ipOrg, ipu)
	tenantOrg := "test-vpc-selection-tenant"
	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tenantOrg}, []string{"FORGE_TENANT_ADMIN"})
	tenant := util.TestBuildTenant(t, dbSession, tenantOrg, "VPC Selection Tenant", &cdbm.TenantConfig{}, tnu)
	site := util.TestBuildSite(t, dbSession, ip, "test-vpc-selection-site", cdbm.SiteStatusPending, nil, ipu)
	vpc := util.TestBuildVpc(t, dbSession, ip, site, tenant, "test-vpc-selection-vpc")
	controllerVpcID := uuid.New()
	vpc.ControllerVpcID = &controllerVpcID
	_, err := dbSession.DB.NewUpdate().Model(vpc).Column("controller_vpc_id").WherePK().Exec(ctx)
	require.NoError(t, err)
	ipBlock := util.TestBuildBuildIPBlock(
		t,
		dbSession,
		"test-vpc-selection-ip-block",
		site,
		ip,
		&tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly,
		"192.0.2.0",
		24,
		cdbm.IPBlockProtocolVersionV4,
		false,
		cdbm.IPBlockStatusReady,
		tnu,
	)
	require.NotNil(t, ipBlock)
	ipv6IPBlock := util.TestBuildBuildIPBlock(
		t,
		dbSession,
		"test-vpc-selection-ipv6-block",
		site,
		ip,
		&tenant.ID,
		cdbm.IPBlockRoutingTypeDatacenterOnly,
		"2001:db8::",
		64,
		cdbm.IPBlockProtocolVersionV6,
		false,
		cdbm.IPBlockStatusReady,
		tnu,
	)
	require.NotNil(t, ipv6IPBlock)
	buildPrefix := func(name, prefix string) *cdbm.VpcPrefix {
		vpcPrefix := util.TestBuildVPCPrefix(
			t,
			dbSession,
			name,
			site,
			tenant,
			vpc.ID,
			&ipBlock.ID,
			&prefix,
			cutil.GetPtr(28),
			cdbm.VpcPrefixStatusReady,
			tnu,
		)
		require.NotNil(t, vpcPrefix)
		return vpcPrefix
	}
	deviceLessPrefix := buildPrefix("test-vpc-selection-prefix-1", "192.0.2.0/28")
	devicePrefix := buildPrefix("test-vpc-selection-prefix-2", "192.0.2.16/28")
	ipv6PrefixValue := "2001:db8::/120"
	ipv6Prefix := util.TestBuildVPCPrefix(
		t,
		dbSession,
		"test-vpc-selection-ipv6-prefix",
		site,
		tenant,
		vpc.ID,
		&ipv6IPBlock.ID,
		&ipv6PrefixValue,
		cutil.GetPtr(120),
		cdbm.VpcPrefixStatusReady,
		tnu,
	)
	require.NotNil(t, ipv6Prefix)

	instanceDAO := cdbm.NewInstanceDAO(dbSession)
	buildInstance := func(name string) *cdbm.Instance {
		instance, createErr := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
			Name:                     name,
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			VpcID:                    vpc.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		})
		require.NoError(t, createErr)
		_, createErr = dbSession.DB.Exec(
			"UPDATE instance SET updated = ? WHERE id = ?",
			time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
			instance.ID,
		)
		require.NoError(t, createErr)
		return instance
	}

	deviceLessInstance := buildInstance("device-less-vpc-selection")
	deviceInstance := buildInstance("device-vpc-selection")
	shortStatusInstance := buildInstance("short-vpc-selection-status")
	nilConfigInstance := buildInstance("nil-config-vpc-selection")
	reportedPowerProfile := "reported-power-profile"
	existingPowerProfile := "existing-power-profile"
	reportedNetworkSecurityGroupID := util.TestBuildNetworkSecurityGroup(t, dbSession, "reported-network-security-group", site, tenant, cdbm.NetworkSecurityGroupStatusReady, tnu).ID
	existingNetworkSecurityGroupID := util.TestBuildNetworkSecurityGroup(t, dbSession, "existing-network-security-group", site, tenant, cdbm.NetworkSecurityGroupStatusReady, tnu).ID
	_, err = dbSession.DB.Exec(
		"UPDATE instance SET power_profile = ?, always_boot_with_custom_ipxe = true, network_security_group_id = ?, updated = ? WHERE id = ?",
		existingPowerProfile,
		existingNetworkSecurityGroupID,
		time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
		deviceInstance.ID,
	)
	require.NoError(t, err)
	_, err = dbSession.DB.Exec(
		"UPDATE instance SET power_profile = ?, always_boot_with_custom_ipxe = true, network_security_group_id = ?, is_missing_on_site = true, updated = ? WHERE id = ?",
		existingPowerProfile,
		existingNetworkSecurityGroupID,
		time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
		nilConfigInstance.ID,
	)
	require.NoError(t, err)
	interfaceDAO := cdbm.NewInterfaceDAO(dbSession)
	createInterface := func(instanceID uuid.UUID, familyMode cdbm.InterfaceVpcIPFamilyMode, isPhysical bool, device *string, deviceInstance, virtualFunctionID *int) *cdbm.Interface {
		ifc, createErr := interfaceDAO.Create(ctx, nil, cdbm.InterfaceCreateInput{
			InstanceID:        instanceID,
			VpcID:             &vpc.ID,
			VpcIPFamilyMode:   &familyMode,
			IsPhysical:        isPhysical,
			Device:            device,
			DeviceInstance:    deviceInstance,
			VirtualFunctionID: virtualFunctionID,
			Status:            cdbm.InterfaceStatusPending,
			CreatedBy:         tnu.ID,
		})
		require.NoError(t, createErr)
		return ifc
	}

	// Keep device-less and device-selected modes on separate Instances, as API
	// validation requires.
	deviceLessIfc := createInterface(deviceLessInstance.ID, cdbm.InterfaceVpcIPFamilyModeDualStack, true, nil, nil, nil)
	device := "BlueField"
	deviceInstanceID := 1
	virtualFunctionID := 2
	deviceIfc := createInterface(deviceInstance.ID, cdbm.InterfaceVpcIPFamilyModeIPv4Only, false, &device, &deviceInstanceID, &virtualFunctionID)
	shortStatusIfc := createInterface(shortStatusInstance.ID, cdbm.InterfaceVpcIPFamilyModeIPv4Only, true, nil, nil, nil)

	deviceLessMac := "02:00:00:00:00:01"
	deviceMac := "02:00:00:00:00:02"
	selection := func(familyMode corev1.InstanceInterfaceIpFamilyMode) *corev1.InstanceInterfaceConfig_Vpc {
		return &corev1.InstanceInterfaceConfig_Vpc{Vpc: &corev1.InstanceInterfaceVpcSelection{
			VpcId:      &corev1.VpcId{Value: controllerVpcID.String()},
			FamilyMode: familyMode,
		}}
	}
	status := func(prefixID uuid.UUID, macAddress, address string, virtualFunctionID *uint32) *corev1.InstanceInterfaceStatus {
		return &corev1.InstanceInterfaceStatus{
			VirtualFunctionId: virtualFunctionID,
			MacAddress:        &macAddress,
			Addresses:         []string{address},
			VpcId:             &corev1.VpcId{Value: controllerVpcID.String()},
			ResolvedVpcPrefixes: &corev1.InstanceInterfaceResolvedVpcPrefixes{
				Ipv4VpcPrefixId: &corev1.VpcPrefixId{Value: prefixID.String()},
			},
		}
	}

	// Core may report observed device data for an Interface whose request did not
	// select a device. Repeated inventory must continue matching it by VPC intent.
	observedDevice := "observed-device"
	deviceLessStatus := status(deviceLessPrefix.ID, deviceLessMac, "192.0.2.10", nil)
	deviceLessStatus.Addresses = append(deviceLessStatus.Addresses, "2001:db8::10")
	deviceLessStatus.ResolvedVpcPrefixes.Ipv6VpcPrefixId = &corev1.VpcPrefixId{Value: ipv6Prefix.ID.String()}
	deviceLessStatus.Device = &observedDevice
	deviceStatus := status(devicePrefix.ID, deviceMac, "192.0.2.20", cutil.GetPtr(uint32(virtualFunctionID)))
	deviceStatus.Device = &device
	deviceStatus.DeviceInstance = uint32(deviceInstanceID)

	inventory := &corev1.InstanceInventory{Instances: []*corev1.Instance{
		{
			Id: &corev1.InstanceId{Value: deviceLessInstance.ControllerInstanceID.String()},
			Config: &corev1.InstanceConfig{
				PowerProfile: &reportedPowerProfile,
				Os:           &corev1.InstanceOperatingSystemConfig{RunProvisioningInstructionsOnEveryBoot: true},
				// Network Security Group inventory has not created a record for this one yet.
				NetworkSecurityGroupId: cutil.GetPtr(uuid.NewString()),
				Network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{
					{
						FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
						NetworkDetails: selection(
							corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_DUAL_STACK,
						),
					},
				}},
			},
			Status: &corev1.InstanceStatus{
				Tenant: &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
				Network: &corev1.InstanceNetworkStatus{
					ConfigsSynced: corev1.SyncState_SYNCED,
					Interfaces:    []*corev1.InstanceInterfaceStatus{deviceLessStatus},
				},
			},
		},
		{
			Id: &corev1.InstanceId{Value: deviceInstance.ControllerInstanceID.String()},
			Config: &corev1.InstanceConfig{
				Os: &corev1.InstanceOperatingSystemConfig{RunProvisioningInstructionsOnEveryBoot: false},
				Network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{
					{
						FunctionType: corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
						NetworkDetails: selection(
							corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_IPV4_ONLY,
						),
						Device:            &device,
						DeviceInstance:    uint32(deviceInstanceID),
						VirtualFunctionId: cutil.GetPtr(uint32(virtualFunctionID)),
					},
				}},
			},
			Status: &corev1.InstanceStatus{
				Tenant: &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
				Network: &corev1.InstanceNetworkStatus{
					ConfigsSynced: corev1.SyncState_SYNCED,
					Interfaces:    []*corev1.InstanceInterfaceStatus{deviceStatus},
				},
			},
		},
		{
			Id: &corev1.InstanceId{Value: shortStatusInstance.ControllerInstanceID.String()},
			Config: &corev1.InstanceConfig{
				NetworkSecurityGroupId: &reportedNetworkSecurityGroupID,
				Network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{
					{
						FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
						NetworkDetails: selection(
							corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_IPV4_ONLY,
						),
					},
				}},
			},
			Status: &corev1.InstanceStatus{
				Tenant: &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
				Network: &corev1.InstanceNetworkStatus{
					ConfigsSynced: corev1.SyncState_SYNCED,
				},
			},
		},
		{
			Id:     &corev1.InstanceId{Value: nilConfigInstance.ControllerInstanceID.String()},
			Config: nil,
			Status: &corev1.InstanceStatus{Tenant: &corev1.InstanceTenantStatus{State: corev1.TenantState_READY}},
		},
	}}

	tSiteClientPool := testTemporalSiteClientPool(t)
	tSiteClientPool.IDClientMap[site.ID.String()] = &tmocks.Client{}
	manager := NewManageInstance(dbSession, tSiteClientPool, &tmocks.Client{}, config.GetTestConfig())
	_, err = manager.UpdateInstancesInDB(ctx, site.ID, inventory)
	require.NoError(t, err)

	// Verify both resolved data and the original VPC selection intent persisted.
	assertResolvedInterface := func(
		ifc *cdbm.Interface,
		expectedPrefixID uuid.UUID,
		expectedSecondaryPrefixID *uuid.UUID,
		expectedFamilyMode cdbm.InterfaceVpcIPFamilyMode,
		expectedMac string,
		expectedAddresses []string,
	) *cdbm.Interface {
		updated, getErr := interfaceDAO.GetByID(ctx, nil, ifc.ID, nil)
		require.NoError(t, getErr)
		require.NotNil(t, updated.VpcPrefixID)
		require.NotNil(t, updated.VpcID)
		require.NotNil(t, updated.VpcIPFamilyMode)
		require.NotNil(t, updated.MacAddress)
		assert.Equal(t, expectedPrefixID, *updated.VpcPrefixID)
		assert.Equal(t, vpc.ID, *updated.VpcID)
		assert.Equal(t, expectedSecondaryPrefixID, updated.SecondaryVpcPrefixID)
		assert.Equal(t, expectedFamilyMode, *updated.VpcIPFamilyMode)
		assert.Equal(t, expectedMac, *updated.MacAddress)
		assert.Equal(t, expectedAddresses, updated.IPAddresses)
		assert.Equal(t, cdbm.InterfaceStatusReady, updated.Status)
		return updated
	}
	updatedDeviceLessIfc := assertResolvedInterface(
		deviceLessIfc,
		deviceLessPrefix.ID,
		&ipv6Prefix.ID,
		cdbm.InterfaceVpcIPFamilyModeDualStack,
		deviceLessMac,
		[]string{"192.0.2.10", "2001:db8::10"},
	)
	require.NotNil(t, updatedDeviceLessIfc.Device)
	assert.Equal(t, observedDevice, *updatedDeviceLessIfc.Device)
	updatedDeviceIfc := assertResolvedInterface(
		deviceIfc,
		devicePrefix.ID,
		nil,
		cdbm.InterfaceVpcIPFamilyModeIPv4Only,
		deviceMac,
		[]string{"192.0.2.20"},
	)
	require.NotNil(t, updatedDeviceIfc.Device)
	assert.Equal(t, device, *updatedDeviceIfc.Device)

	reportedProfilePersisted, err := instanceDAO.GetByID(ctx, nil, deviceLessInstance.ID, nil, false)
	require.NoError(t, err)
	require.NotNil(t, reportedProfilePersisted.PowerProfile)
	assert.Equal(t, reportedPowerProfile, *reportedProfilePersisted.PowerProfile)
	// An Instance update sends the stored boot flag to the Site, so it must follow the Site's.
	assert.True(t, reportedProfilePersisted.AlwaysBootWithCustomIpxe)
	// A Network Security Group without a record yet is deferred without losing the rest of the update.
	assert.Nil(t, reportedProfilePersisted.NetworkSecurityGroupID)

	existingProfileCleared, err := instanceDAO.GetByID(ctx, nil, deviceInstance.ID, nil, false)
	require.NoError(t, err)
	assert.Nil(t, existingProfileCleared.PowerProfile)
	assert.False(t, existingProfileCleared.AlwaysBootWithCustomIpxe)
	// A Network Security Group detached on the Site must not be attached again by the next update.
	assert.Nil(t, existingProfileCleared.NetworkSecurityGroupID)

	// The Network Security Group is the only difference the Site reports for this Instance.
	reportedGroupPersisted, err := instanceDAO.GetByID(ctx, nil, shortStatusInstance.ID, nil, false)
	require.NoError(t, err)
	require.NotNil(t, reportedGroupPersisted.NetworkSecurityGroupID)
	assert.Equal(t, reportedNetworkSecurityGroupID, *reportedGroupPersisted.NetworkSecurityGroupID)

	// A config without an aligned status entry must leave its Interface untouched.
	shortStatusUnchanged, err := interfaceDAO.GetByID(ctx, nil, shortStatusIfc.ID, nil)
	require.NoError(t, err)
	assert.Nil(t, shortStatusUnchanged.VpcPrefixID)
	assert.Nil(t, shortStatusUnchanged.SecondaryVpcPrefixID)
	assert.Equal(t, vpc.ID, *shortStatusUnchanged.VpcID)
	assert.Equal(t, cdbm.InterfaceVpcIPFamilyModeIPv4Only, *shortStatusUnchanged.VpcIPFamilyMode)
	assert.Nil(t, shortStatusUnchanged.MacAddress)
	assert.Equal(t, cdbm.InterfaceStatusPending, shortStatusUnchanged.Status)

	// An incomplete inventory entry must not panic or clear persisted state.
	nilConfigUnchanged, err := instanceDAO.GetByID(ctx, nil, nilConfigInstance.ID, nil, false)
	require.NoError(t, err)
	require.NotNil(t, nilConfigUnchanged.PowerProfile)
	assert.Equal(t, existingPowerProfile, *nilConfigUnchanged.PowerProfile)
	assert.True(t, nilConfigUnchanged.AlwaysBootWithCustomIpxe)
	require.NotNil(t, nilConfigUnchanged.NetworkSecurityGroupID)
	assert.Equal(t, existingNetworkSecurityGroupID, *nilConfigUnchanged.NetworkSecurityGroupID)
	assert.True(t, nilConfigUnchanged.IsMissingOnSite)

	// Pending inventory is not authoritative enough to clear either resolution.
	inventory.Instances[0].Status.Network.Interfaces[0].ResolvedVpcPrefixes = nil
	inventory.Instances[0].Status.Network.ConfigsSynced = corev1.SyncState_PENDING
	_, err = dbSession.DB.Exec(
		"UPDATE instance SET updated = ? WHERE id = ?",
		time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
		deviceLessInstance.ID,
	)
	require.NoError(t, err)
	_, err = manager.UpdateInstancesInDB(ctx, site.ID, inventory)
	require.NoError(t, err)

	pendingEmptyResolution, err := interfaceDAO.GetByID(ctx, nil, deviceLessIfc.ID, nil)
	require.NoError(t, err)
	require.NotNil(t, pendingEmptyResolution.VpcPrefixID)
	assert.Equal(t, deviceLessPrefix.ID, *pendingEmptyResolution.VpcPrefixID)
	require.NotNil(t, pendingEmptyResolution.SecondaryVpcPrefixID)
	assert.Equal(t, ipv6Prefix.ID, *pendingEmptyResolution.SecondaryVpcPrefixID)

	// Pending partial inventory also preserves an omitted secondary resolution.
	inventory.Instances[0].Status.Network.Interfaces[0].ResolvedVpcPrefixes = &corev1.InstanceInterfaceResolvedVpcPrefixes{
		Ipv4VpcPrefixId: &corev1.VpcPrefixId{Value: deviceLessPrefix.ID.String()},
	}
	_, err = dbSession.DB.Exec(
		"UPDATE instance SET updated = ? WHERE id = ?",
		time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
		deviceLessInstance.ID,
	)
	require.NoError(t, err)
	_, err = manager.UpdateInstancesInDB(ctx, site.ID, inventory)
	require.NoError(t, err)

	pendingResolution, err := interfaceDAO.GetByID(ctx, nil, deviceLessIfc.ID, nil)
	require.NoError(t, err)
	require.NotNil(t, pendingResolution.VpcPrefixID)
	assert.Equal(t, deviceLessPrefix.ID, *pendingResolution.VpcPrefixID)
	require.NotNil(t, pendingResolution.SecondaryVpcPrefixID)
	assert.Equal(t, ipv6Prefix.ID, *pendingResolution.SecondaryVpcPrefixID)
	assert.Equal(t, cdbm.InterfaceStatusReady, pendingResolution.Status)
	require.NotNil(t, pendingResolution.VpcID)
	assert.Equal(t, vpc.ID, *pendingResolution.VpcID)
	require.NotNil(t, pendingResolution.VpcIPFamilyMode)
	assert.Equal(t, cdbm.InterfaceVpcIPFamilyModeDualStack, *pendingResolution.VpcIPFamilyMode)

	// Synchronized partial inventory authoritatively clears only the stale
	// secondary resolution while preserving the reported primary.
	inventory.Instances[0].Status.Network.ConfigsSynced = corev1.SyncState_SYNCED
	_, err = dbSession.DB.Exec(
		"UPDATE instance SET updated = ? WHERE id = ?",
		time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
		deviceLessInstance.ID,
	)
	require.NoError(t, err)
	_, err = manager.UpdateInstancesInDB(ctx, site.ID, inventory)
	require.NoError(t, err)

	primaryOnlyResolution, err := interfaceDAO.GetByID(ctx, nil, deviceLessIfc.ID, nil)
	require.NoError(t, err)
	require.NotNil(t, primaryOnlyResolution.VpcPrefixID)
	assert.Equal(t, deviceLessPrefix.ID, *primaryOnlyResolution.VpcPrefixID)
	assert.Nil(t, primaryOnlyResolution.SecondaryVpcPrefixID)

	// Synchronized inventory with no resolution clears the remaining primary.
	inventory.Instances[0].Status.Network.Interfaces[0].ResolvedVpcPrefixes = nil
	_, err = dbSession.DB.Exec(
		"UPDATE instance SET updated = ? WHERE id = ?",
		time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
		deviceLessInstance.ID,
	)
	require.NoError(t, err)
	_, err = manager.UpdateInstancesInDB(ctx, site.ID, inventory)
	require.NoError(t, err)

	clearedResolution, err := interfaceDAO.GetByID(ctx, nil, deviceLessIfc.ID, nil)
	require.NoError(t, err)
	assert.Nil(t, clearedResolution.VpcPrefixID)
	assert.Nil(t, clearedResolution.SecondaryVpcPrefixID)
	require.NotNil(t, clearedResolution.VpcID)
	assert.Equal(t, vpc.ID, *clearedResolution.VpcID)
	require.NotNil(t, clearedResolution.VpcIPFamilyMode)
	assert.Equal(t, cdbm.InterfaceVpcIPFamilyModeDualStack, *clearedResolution.VpcIPFamilyMode)

	prefixTests := []struct {
		name          string
		status        *corev1.InstanceInterfaceStatus
		wantPrefixes  []string
		wantAddresses []string
	}{
		{
			name: "dual-stack prefixes with only an IPv4 address",
			status: &corev1.InstanceInterfaceStatus{
				Addresses: []string{"192.0.2.10"},
				Prefixes:  []string{"192.0.2.0/28", "2001:db8::/64"},
			},
			wantPrefixes:  []string{"192.0.2.0/28", "2001:db8::/64"},
			wantAddresses: []string{"192.0.2.10"},
		},
		{
			name: "SLAAC prefix without a fixed address",
			status: &corev1.InstanceInterfaceStatus{
				Prefixes: []string{"2001:db8::/64"},
			},
			wantPrefixes:  []string{"2001:db8::/64"},
			wantAddresses: []string{},
		},
		{
			name:          "present status clears removed prefixes",
			status:        &corev1.InstanceInterfaceStatus{},
			wantPrefixes:  []string{},
			wantAddresses: []string{},
		},
		{
			name:          "missing status preserves prefixes",
			wantPrefixes:  []string{"2001:db8:1::/64"},
			wantAddresses: []string{"2001:db8:1::10"},
		},
	}
	for _, tt := range prefixTests {
		t.Run("interface prefixes/"+tt.name, func(t *testing.T) {
			_, err := interfaceDAO.Update(ctx, nil, cdbm.InterfaceUpdateInput{
				InterfaceID: deviceLessIfc.ID,
				IPPrefixes:  []string{"2001:db8:1::/64"},
				IpAddresses: []string{"2001:db8:1::10"},
			})
			require.NoError(t, err)
			_, err = dbSession.DB.Exec(
				"UPDATE instance SET updated = ? WHERE id = ?",
				time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
				deviceLessInstance.ID,
			)
			require.NoError(t, err)
			inventory.Instances[0].Status.Network.Interfaces = []*corev1.InstanceInterfaceStatus{tt.status}
			_, err = manager.UpdateInstancesInDB(ctx, site.ID, inventory)
			require.NoError(t, err)
			persisted, err := interfaceDAO.GetByID(ctx, nil, deviceLessIfc.ID, nil)
			require.NoError(t, err)
			assert.Equal(t, tt.wantPrefixes, persisted.IPPrefixes)
			assert.Equal(t, tt.wantAddresses, persisted.IPAddresses)
		})
	}
}

func TestManageInstance_deleteInstanceFromDB(t *testing.T) {
	ctx := context.Background()

	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org-1"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.New().String(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "testIP", ipOrg, ipu)

	tnOrg := "test-tenant-org-1"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.New().String(), []string{tnOrg}, tnRoles)
	tenant := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)

	site := util.TestBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusPending, nil, ipu)
	vpc := util.TestBuildVpc(t, dbSession, ip, site, tenant, "testVpc")
	machine := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, cutil.GetPtr("mcTypeTest"), cutil.GetPtr(true), cdbm.MachineStatusInUse)
	_, metadataErr := cdbm.NewMachineDAO(dbSession).Update(ctx, nil, cdbm.MachineUpdateInput{
		MachineID: machine.ID,
		Metadata:  &cdbm.SiteControllerMachine{Machine: &corev1.Machine{State: cdbm.ControllerMachineStateReady}},
	})
	require.NoError(t, metadataErr)
	allocation := util.TestBuildAllocation(t, dbSession, ip, tenant, site, "testAllocation")
	instanceType := util.TestBuildInstanceType(t, dbSession, ip, site, "testInstanceType")
	_ = util.TestBuildAllocationContraints(t, dbSession, allocation, cdbm.AllocationResourceTypeInstanceType, instanceType.ID, cdbm.AllocationConstraintTypeReserved, 5, ipu)
	operatingSystem := util.TestBuildOperatingSystem(t, dbSession, "testOS")

	isd := cdbm.NewInstanceDAO(dbSession)

	instance, err := isd.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test1",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine.ID,
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusTerminating,
			PowerStatus:              cutil.GetPtr(cdbm.InstancePowerStatusBootCompleted),
			CreatedBy:                tnu.ID,
		},
	)
	require.NoError(t, err)

	ibp := util.TestBuildInfiniBandPartition(t, dbSession, "ibpart", site, tenant, nil, cdbm.InfiniBandPartitionStatusReady, false)
	nvlp := util.TestBuildNVLinkLogicalPartition(t, dbSession, "nvlp", cutil.GetPtr("nvlp"), site, tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)

	ibiDAO := cdbm.NewInfiniBandInterfaceDAO(dbSession)
	_, err = ibiDAO.Create(ctx, nil, cdbm.InfiniBandInterfaceCreateInput{
		InstanceID:            instance.ID,
		SiteID:                site.ID,
		InfiniBandPartitionID: ibp.ID,
		Device:                "ib0",
		DeviceInstance:        0,
		IsPhysical:            true,
		Status:                cdbm.InfiniBandInterfaceStatusReady,
		CreatedBy:             tnu.ID,
	})
	require.NoError(t, err)

	nvliDAO := cdbm.NewNVLinkInterfaceDAO(dbSession)
	_, err = nvliDAO.Create(ctx, nil, cdbm.NVLinkInterfaceCreateInput{
		InstanceID:               instance.ID,
		SiteID:                   site.ID,
		NVLinkLogicalPartitionID: nvlp.ID,
		DeviceInstance:           0,
		Status:                   cdbm.NVLinkInterfaceStatusReady,
		CreatedBy:                tnu.ID,
	})
	require.NoError(t, err)

	// Add SSH Key Group Instance Association
	skg := util.TestBuildSSHKeyGroup(t, dbSession, "test-ssh-key-group-1", tnOrg, nil, tenant.ID, cutil.GetPtr("fbc692b61ffef6fbfc38a3833f6b7e7ae508da75"), cdbm.SSHKeyGroupStatusSynced, tnu.ID)
	_ = util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg.ID, site.ID, cutil.GetPtr("V1-1234567890"), cdbm.SSHKeyGroupSiteAssociationStatusSynced, tnu.ID)
	_ = util.TestBuildSSHKeyGroupInstanceAssociation(t, dbSession, skg.ID, site.ID, instance.ID, tnu.ID)

	// Add DPU Extension Service Deployment
	des := util.TestBuildDpuExtensionService(t, dbSession, "test-dpu-extension-service-1", site, tenant, cdbm.DpuExtensionServiceServiceTypeKubernetesPod, cutil.GetPtr("V1-1234567890"),
		&cdbm.DpuExtensionServiceVersionInfo{
			Version:        "V1-1234567890",
			Data:           "test-data",
			HasCredentials: true,
			Created:        time.Now(),
		}, []string{"V1-1234567890"}, cdbm.DpuExtensionServiceStatusReady, ipu)
	_ = util.TestBuildDpuExtensionServiceDeployment(t, dbSession, des.ID, site.ID, tenant.ID, instance.ID, "V1-1234567890", cdbm.DpuExtensionServiceDeploymentStatusRunning, tnu)

	// Deleting and replacement Interfaces together can exceed the default page limit
	subnet := util.TestBuildSubnet(t, dbSession, tenant, vpc, "testSubnet", cdbm.SubnetStatusReady, cutil.GetPtr(uuid.New()))
	for i := range cdbp.DefaultLimit + 1 {
		util.TestBuildInterface(t, dbSession, &instance.ID, &subnet.ID, nil, i == 0, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusReady)
	}

	tx, err := cdb.BeginTx(ctx, dbSession, &sql.TxOptions{})
	require.NoError(t, err)

	tSiteClientPool := testTemporalSiteClientPool(t)
	wtc := &tmocks.Client{}
	cfg := config.GetTestConfig()
	ms := NewManageInstance(dbSession, tSiteClientPool, wtc, cfg)

	err = ms.deleteInstanceFromDB(ctx, tx, instance, zerolog.Nop())
	require.NoError(t, err)
	// Neither the deletion nor the restored Ready state is visible before commit.
	beforeCommit, readErr := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, machine.ID, nil, false)
	require.NoError(t, readErr)
	assert.True(t, beforeCommit.IsAssigned)
	assert.Equal(t, cdbm.MachineStatusInUse, beforeCommit.Status)
	statusDAO := cdbm.NewStatusDetailDAO(dbSession)
	historyFilter := cdbm.StatusDetailFilterInput{EntityIDs: []string{machine.ID}}
	pendingHistory, _, readErr := statusDAO.GetAll(ctx, tx, historyFilter, cdbp.PageInput{})
	require.NoError(t, readErr)
	require.Len(t, pendingHistory, 1)
	assert.Equal(t, cdbm.MachineStatusReady, pendingHistory[0].Status)
	assert.Equal(t, cutil.GetPtr(cdbm.MachineStatusReadyMessage), pendingHistory[0].Message)
	visibleHistory, _, readErr := statusDAO.GetAll(ctx, nil, historyFilter, cdbp.PageInput{})
	require.NoError(t, readErr)
	assert.Empty(t, visibleHistory, "release history must not be visible before commit")
	require.NoError(t, tx.Commit())
	visibleHistory, _, readErr = statusDAO.GetAll(ctx, nil, historyFilter, cdbp.PageInput{})
	require.NoError(t, readErr)
	assert.Equal(t, pendingHistory, visibleHistory)
	afterCommit, readErr := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, machine.ID, nil, false)
	require.NoError(t, readErr)
	assert.False(t, afterCommit.IsAssigned)
	assert.Equal(t, cdbm.MachineStatusReady, afterCommit.Status)
	_, readErr = isd.GetByID(ctx, nil, instance.ID, nil, false)
	assert.ErrorIs(t, readErr, cdb.ErrDoesNotExist)

	ifcs, _, err := cdbm.NewInterfaceDAO(dbSession).GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	require.NoError(t, err)
	require.Empty(t, ifcs)

	ibis, _, err := ibiDAO.GetAll(ctx, nil, cdbm.InfiniBandInterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	require.NoError(t, err)
	require.Empty(t, ibis)

	nvlis, _, err := nvliDAO.GetAll(ctx, nil, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	require.NoError(t, err)
	require.Empty(t, nvlis)

	skgiaDAO := cdbm.NewSSHKeyGroupInstanceAssociationDAO(dbSession)
	skgias, _, err := skgiaDAO.GetAll(ctx, nil, cdbm.SSHKeyGroupInstanceAssociationFilterInput{
		InstanceIDs: []uuid.UUID{instance.ID},
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	require.NoError(t, err)
	require.Empty(t, skgias)

	desdDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession)
	desds, _, err := desdDAO.GetAll(ctx, nil, cdbm.DpuExtensionServiceDeploymentFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	require.NoError(t, err)
	require.Empty(t, desds)
}

func TestManageInstance_clearMachineIsAssigned(t *testing.T) {
	ctx := context.Background()
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)
	user := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"release-history"}, []string{"FORGE_PROVIDER_ADMIN"})
	provider := util.TestBuildInfrastructureProvider(t, dbSession, "release-history", "release-history", user)
	site := util.TestBuildSite(t, dbSession, provider, "release-history", cdbm.SiteStatusPending, nil, user)
	manager := ManageInstance{dbSession: dbSession}

	for _, tc := range []struct {
		name      string
		status    string
		coreState string
		rollback  bool
	}{
		{"Ready restoration rolls back", cdbm.MachineStatusInUse, cdbm.ControllerMachineStateReady, true},
		{"release waits for Core readiness", cdbm.MachineStatusInUse, "Assigned", false},
		{"release preserves Error", cdbm.MachineStatusError, cdbm.ControllerMachineStateReady, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			machine := util.TestBuildMachine(t, dbSession, provider.ID, site.ID, nil, cutil.GetPtr(true), tc.status)
			machineDAO := cdbm.NewMachineDAO(dbSession)
			_, err := machineDAO.Update(ctx, nil, cdbm.MachineUpdateInput{
				MachineID: machine.ID,
				Metadata:  &cdbm.SiteControllerMachine{Machine: &corev1.Machine{State: tc.coreState}},
			})
			require.NoError(t, err)
			tx, err := cdb.BeginTx(ctx, dbSession, nil)
			require.NoError(t, err)
			t.Cleanup(func() { _ = tx.Rollback() })
			require.NoError(t, manager.clearMachineIsAssigned(ctx, tx, zerolog.Nop(), machine.ID))
			if tc.rollback {
				require.NoError(t, tx.Rollback())
			} else {
				require.NoError(t, tx.Commit())
			}
			persisted, err := machineDAO.GetByID(ctx, nil, machine.ID, nil, false)
			require.NoError(t, err)
			assert.Equal(t, tc.rollback, persisted.IsAssigned)
			assert.Equal(t, tc.status, persisted.Status)
			details, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{machine.ID}}, cdbp.PageInput{})
			require.NoError(t, err)
			assert.Empty(t, details, "unchanged or rolled-back status must not add history")
		})
	}
}

// TestManageInstance_UpdateInstancesInDB verifies reported resource state persists, including recent deployment writes and service VPC selections during cleanup.
func TestManageInstance_UpdateInstancesInDB(t *testing.T) {
	ctx := context.Background()

	dbSession := util.TestInitDB(t)
	defer dbSession.Close()

	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org-1"
	ipRoles := []string{"FORGE_PROVIDER_ADMIN"}

	ipu := util.TestBuildUser(t, dbSession, uuid.New().String(), []string{ipOrg}, ipRoles)
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "testIP", ipOrg, ipu)

	tnOrg := "test-tenant-org-1"
	tnRoles := []string{"FORGE_TENANT_ADMIN"}

	tnu := util.TestBuildUser(t, dbSession, uuid.New().String(), []string{tnOrg}, tnRoles)
	tenant := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)

	site := util.TestBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusPending, nil, ipu)
	vpc := util.TestBuildVpc(t, dbSession, ip, site, tenant, "testVpc")
	subnet1 := util.TestBuildSubnet(t, dbSession, tenant, vpc, "testSubnet1", cdbm.SubnetStatusPending, cutil.GetPtr(uuid.New()))
	subnet2 := util.TestBuildSubnet(t, dbSession, tenant, vpc, "testSubnet2", cdbm.SubnetStatusPending, cutil.GetPtr(uuid.New()))
	subnet3 := util.TestBuildSubnet(t, dbSession, tenant, vpc, "testSubnet2", cdbm.SubnetStatusPending, nil)

	ipb1 := util.TestBuildBuildIPBlock(t, dbSession, "testipb", site, ip, &tenant.ID, cdbm.IPBlockRoutingTypeDatacenterOnly, "192.168.0.0", 24, cdbm.IPBlockProtocolVersionV4, false, cdbm.IPBlockStatusReady, tnu)
	assert.NotNil(t, ipb1)
	vpcPrefix1 := util.TestBuildVPCPrefix(t, dbSession, "test-vpcprefix-1", site, tenant, vpc.ID, &ipb1.ID, cutil.GetPtr("192.168.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)
	vpcPrefix2 := util.TestBuildVPCPrefix(t, dbSession, "test-vpcprefix-2", site, tenant, vpc.ID, &ipb1.ID, cutil.GetPtr("192.172.0.0/24"), cutil.GetPtr(24), cdbm.VpcPrefixStatusReady, tnu)

	partition1 := util.TestBuildInfiniBandPartition(t, dbSession, "test-partition-1", site, tenant, cutil.GetPtr(uuid.New()), cdbm.InfiniBandPartitionStatusProvisioning, false)

	nvllPartition1 := util.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvlinklpartition-1", nil, site, tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)
	assert.NotNil(t, nvllPartition1)

	machine1 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine2 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine3 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine4 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine5 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine6 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine7 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine8 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine9 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine10 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine11 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine13 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine15 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	machine19 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)

	allocation := util.TestBuildAllocation(t, dbSession, ip, tenant, site, "testAllocation")
	instanceType := util.TestBuildInstanceType(t, dbSession, ip, site, "testInstanceType")
	_ = util.TestBuildAllocationContraints(t, dbSession, allocation, cdbm.AllocationResourceTypeInstanceType, instanceType.ID, cdbm.AllocationConstraintTypeReserved, 7, ipu)
	operatingSystem := util.TestBuildOperatingSystem(t, dbSession, "testOS")

	instanceDAO := cdbm.NewInstanceDAO(dbSession)
	sdDAO := cdbm.NewStatusDetailDAO(dbSession)

	// Instance 1 receives updates from Site Controller, namely status update and Instance Subnet status, attribute updates
	instance1, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-1",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine1.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance1.ID.String())
	assert.NoError(t, err)

	interface1 := util.TestBuildInterface(t, dbSession, &instance1.ID, &subnet1.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, interface1)
	interface2 := util.TestBuildInterface(t, dbSession, &instance1.ID, &subnet2.ID, nil, false, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, interface2)
	interface3 := util.TestBuildInterface(t, dbSession, &instance1.ID, &subnet3.ID, nil, false, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, interface3)

	ibInterface1 := util.TestBuildInfiniBandInterface(t, dbSession, instance1.ID, site.ID, partition1.ID, "MT2910 Family [ConnectX-7]", 0, true, nil, cdbm.InfiniBandInterfaceStatusPending, false)
	assert.NotNil(t, ibInterface1)

	ibInterface2 := util.TestBuildInfiniBandInterface(t, dbSession, instance1.ID, site.ID, partition1.ID, "MT2910 Family [ConnectX-7]", 1, true, nil, cdbm.InfiniBandInterfaceStatusPending, false)
	assert.NotNil(t, ibInterface2)

	ibInterface3 := util.TestBuildInfiniBandInterface(t, dbSession, instance1.ID, site.ID, partition1.ID, "MT2910 Family [ConnectX-7]", 2, true, nil, cdbm.InfiniBandInterfaceStatusDeleting, false)
	assert.NotNil(t, ibInterface3)

	// Make Deleting InfiniBand row old enough to pass IsTimeWithinStaleInventoryThreshold deferral during inventory reconcile
	_, err = dbSession.DB.Exec("UPDATE infiniband_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), ibInterface3.ID.String())
	assert.NoError(t, err)

	// NVLink Interfaces
	nvlinkInterface1 := util.TestBuildNVLinkInterface(t, dbSession, instance1.ID, site.ID, nvllPartition1.ID, cutil.GetPtr(""), 0, nil, nil, cdbm.NVLinkInterfaceStatusPending)
	assert.NotNil(t, nvlinkInterface1)

	nvlinkInterface2 := util.TestBuildNVLinkInterface(t, dbSession, instance1.ID, site.ID, nvllPartition1.ID, cutil.GetPtr(""), 1, nil, nil, cdbm.NVLinkInterfaceStatusPending)
	assert.NotNil(t, nvlinkInterface2)

	nvlinkInterface3 := util.TestBuildNVLinkInterface(t, dbSession, instance1.ID, site.ID, nvllPartition1.ID, cutil.GetPtr(""), 2, cutil.GetPtr("e1f2a30200d71e9f"), nil, cdbm.NVLinkInterfaceStatusDeleting)
	assert.NotNil(t, nvlinkInterface3)

	// Set updated earlier than the inventory receipt interval for nvlinkInterface3, making it stale
	_, err = dbSession.DB.Exec("UPDATE nvlink_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkInterface3.ID.String())
	assert.NoError(t, err)

	nvlinkInterface4 := util.TestBuildNVLinkInterface(t, dbSession, instance1.ID, site.ID, nvllPartition1.ID, cutil.GetPtr(""), 3, nil, nil, cdbm.NVLinkInterfaceStatusPending)
	assert.NotNil(t, nvlinkInterface4)

	// Instance 2 is in Terminating state and gets deleted when missing from Site Controller inventory
	instance2, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-2",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine2.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusTerminating,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created and updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET created = ?, updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance2.ID.String())
	assert.NoError(t, err)

	instance2Subnet := util.TestBuildInterface(t, dbSession, &instance2.ID, &subnet1.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, instance2Subnet)

	skg1 := util.TestBuildSSHKeyGroup(t, dbSession, "test-sshkeygroup-1", tnOrg, cutil.GetPtr("test1"), tenant.ID, cutil.GetPtr("122345"), cdbm.SSHKeyGroupStatusSyncing, tnu.ID)
	assert.NotNil(t, skg1)
	skgsa1 := util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, skg1.ID, site.ID, cutil.GetPtr("1134"), cdbm.SSHKeyGroupSiteAssociationStatusSyncing, tnu.ID)
	assert.NotNil(t, skgsa1)
	skgia1 := util.TestBuildSSHKeyGroupInstanceAssociation(t, dbSession, skg1.ID, site.ID, instance2.ID, tnu.ID)
	assert.NotNil(t, skgia1)

	// Instance 3 is missing from Site Controller inventory, has controller ID, hence missing flag gets set and error raised
	instance3, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "Test Instance 3",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine3.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)
	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance3.ID.String())
	assert.NoError(t, err)

	// Set updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance3.ID.String())
	assert.NoError(t, err)

	instance3Subnet := util.TestBuildInterface(t, dbSession, &instance3.ID, &subnet1.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, instance3Subnet)

	// Instance 4 is missing from Site Controller inventory and does not have controller ID, hence missing flag does not get set
	instance4, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "Test Instance 4",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine4.ID,
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance4.ID.String())
	assert.NoError(t, err)

	instance4Subnet := util.TestBuildInterface(t, dbSession, &instance4.ID, &subnet1.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusError)
	assert.NotNil(t, instance4Subnet)

	// Instance 5 is in Terminating state and does not get set back to Ready state from stale inventory
	instance5, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "Test Instance 5",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine5.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			PhoneHomeEnabled:         true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusTerminating,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance5.ID.String())
	assert.NoError(t, err)

	// Instance 6 is in Error state and gets restored to Ready state from inventory
	instance6, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "Test Instance 6",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine6.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			PhoneHomeEnabled:         true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusError,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)
	_, err = instanceDAO.Update(ctx, nil, cdbm.InstanceUpdateInput{InstanceID: instance6.ID, InstanceUpdateCommonInput: cdbm.InstanceUpdateCommonInput{IsMissingOnSite: cutil.GetPtr(true)}})
	assert.Nil(t, err)

	// Set updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance6.ID.String())
	assert.NoError(t, err)

	// Instance 7 does not have controller Instance ID set and is present in inventory, and gets controller Instance ID set
	instance7, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "Test Instance 7",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine7.ID,
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			PhoneHomeEnabled:         true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance7.ID.String())
	assert.NoError(t, err)

	// Instance 8 is in Terminating state and has no controller ID, gets deleted on inventory update
	instance8, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "Test Instance 8",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine8.ID,
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			PhoneHomeEnabled:         true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusTerminating,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created and updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET created = ?, updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance8.ID.String())
	assert.NoError(t, err)

	// Instance 9 is in Ready state and power status is Rebooting, gets set to BootCompleted
	instance9, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "Test Instance 9",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine9.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			PhoneHomeEnabled:         true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusReady,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance9.ID.String())
	assert.NoError(t, err)

	var vfID uint32 = 1
	macAddress := "2F-FC-34-AE-9C-2A"
	ipAddresses := []string{"200.32.11.190", "51aa:f78b:ffb0:1c58:7bee:b9e7:bf35:0962"}
	requestedIpAddress := "10.0.0.15"
	routingProfilePrefixes := []string{"192.0.2.0/24", "2001:db8::/64"}

	// Instance 10 is already set to Error/marked as missing, no new status details is created for it when it's reported missing again
	instance10, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-10",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine10.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusError,
			CreatedBy:                tnu.ID,
		},
	)
	assert.NoError(t, err)
	// Update creation timestamp to be earlier than inventory processing interval
	_, err = dbSession.DB.Exec("UPDATE instance SET is_missing_on_site = true, created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance10.ID.String())
	assert.NoError(t, err)

	// Set updated earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance10.ID.String())
	assert.NoError(t, err)

	// Create status detail for instance 10
	_, err = sdDAO.Create(ctx, nil, cdbm.StatusDetailCreateInput{EntityID: instance10.ID.String(), Status: instance10.Status, Message: cutil.GetPtr("Instance is missing on Site")})
	assert.NoError(t, err)

	// Instance 11 receives updates from Site Controller, namely status update and Instance VPC Prefix status, attribute updates
	instance11, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-11",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine11.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			NetworkSecurityGroupPropagationDetails: &cdbm.NetworkSecurityGroupPropagationDetails{
				NetworkSecurityGroupPropagationObjectStatus: &corev1.NetworkSecurityGroupPropagationObjectStatus{},
			},
			CreatedBy: tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance11.ID.String())
	assert.NoError(t, err)

	// Replicate the bug fix test
	ifcvpc0 := util.TestBuildInterface(t, dbSession, &instance11.ID, nil, &vpcPrefix1.ID, true, cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"), nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, ifcvpc0)
	_, err = cdbm.NewInterfaceDAO(dbSession).Update(ctx, nil, cdbm.InterfaceUpdateInput{
		InterfaceID: ifcvpc0.ID,
		InlineRoutingProfile: &cdbm.InterfaceInlineRoutingProfile{
			AllowedAnycastPrefixes: []string{"198.51.100.0/24"},
		},
	})
	assert.Nil(t, err)

	ifcvpc0_1 := util.TestBuildInterface(t, dbSession, &instance11.ID, nil, &vpcPrefix1.ID, false, cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"), nil, cutil.GetPtr(1), &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, ifcvpc0_1)

	ifcvpc1 := util.TestBuildInterface(t, dbSession, &instance11.ID, nil, &vpcPrefix1.ID, true, cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"), cutil.GetPtr(1), nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, ifcvpc1)

	ifcvpc1_1 := util.TestBuildInterface(t, dbSession, &instance11.ID, nil, &vpcPrefix1.ID, false, cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"), cutil.GetPtr(1), cutil.GetPtr(1), &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, ifcvpc1_1)

	// Instance 12 is defined below

	// Instance 13 receives updates from Site Controller but same status as current
	instance13, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-11",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine13.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)
	util.TestBuildStatusDetail(t, dbSession, instance13.ID.String(), cdbm.InstanceStatusProvisioning, cutil.GetPtr("Instance is being provisioned on Site"))

	// Instance 14 receives updates from Site Controller, but cloud DB saw an update that was too recent.
	instance14, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-1",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine1.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)
	util.TestBuildStatusDetail(t, dbSession, instance14.ID.String(), cdbm.InstanceStatusProvisioning, cutil.GetPtr("Instance is being provisioned on Site"))

	// Instance 15 is in Configuring state and gets set to Ready
	// Make sure the interfaces are deleted and pending one is converted to ready

	// Instance 15 receives updates from Site Controller, namely status update and Instance VPC Prefix status, attribute updates
	instance15, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-15",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine15.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusConfiguring,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance15.ID.String())
	assert.NoError(t, err)

	ifcvpc_deleting := util.TestBuildInterface(t, dbSession, &instance15.ID, nil, &vpcPrefix1.ID, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusDeleting)
	assert.NotNil(t, ifcvpc_deleting)

	ifcvpc_pending := util.TestBuildInterface(t, dbSession, &instance15.ID, nil, &vpcPrefix2.ID, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, ifcvpc_pending)
	_, err = cdbm.NewInterfaceDAO(dbSession).Update(ctx, nil, cdbm.InterfaceUpdateInput{
		InterfaceID:        ifcvpc_pending.ID,
		RequestedIpAddress: &requestedIpAddress,
		InlineRoutingProfile: &cdbm.InterfaceInlineRoutingProfile{
			AllowedAnycastPrefixes: []string{"198.51.100.0/24"},
		},
	})
	assert.Nil(t, err)

	// Instance 16 starts with an initial TPM EK certificate and gets updated with a new certificate value
	machine16 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	instance16, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-16",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine16.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			// Start with an initial TPM EK certificate
			TpmEkCertificate: cutil.GetPtr("initial-cert-value"),
			CreatedBy:        tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance16.ID.String())
	assert.NoError(t, err)

	// Instance 17 starts with nil TPM EK certificate and gets updated with a certificate value
	machine17 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	instance17, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-17",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine17.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			// Start with nil TPM EK certificate
			TpmEkCertificate: nil,
			CreatedBy:        tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance17.ID.String())
	assert.NoError(t, err)

	// Sample base64 encoded TPM EK certificate (truncated for brevity but realistic format)
	tpmEKCertBase64 := "MIICXjCCAUYCFGvJgf1k9b2LqK2F3VzjRkGbXfGGMA0GCSqGSIb3DQEBCwUAMCMxITAfBgNVBAMMGFRQTSBFSyBDZXJ0aWZpY2F0ZSBUZXN0MB4XDTIzMTAwMTA4MDAzNVoXDTMzMDkyODA4MDAzNVowIzEhMB8GA1UEAwwYVFBNIEVLIENlcnRpZmljYXRlIFRlc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQC8uKdyQ1P+KqHGfyJLIvJhDzQ3rHnS"

	// Instance 18 receives updates from Site Controller, namely status update and Instance Subnet status, attribute updates
	machine18 := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	instance18, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-18",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine18.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.Nil(t, err)

	// Set created earlier than the inventory receipt interval
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance18.ID.String())
	assert.NoError(t, err)

	interface18_1 := util.TestBuildInterface(t, dbSession, &instance18.ID, &subnet1.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, interface18_1)
	interface18_2 := util.TestBuildInterface(t, dbSession, &instance18.ID, &subnet2.ID, nil, false, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, interface18_2)
	interface18_3 := util.TestBuildInterface(t, dbSession, &instance18.ID, &subnet3.ID, nil, false, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	assert.NotNil(t, interface18_3)

	ibInterface18_1 := util.TestBuildInfiniBandInterface(t, dbSession, instance18.ID, site.ID, partition1.ID, "MT2910 Family [ConnectX-7]", 0, true, nil, cdbm.InfiniBandInterfaceStatusDeleting, false)
	assert.NotNil(t, ibInterface18_1)

	ibInterface18_2 := util.TestBuildInfiniBandInterface(t, dbSession, instance18.ID, site.ID, partition1.ID, "MT2910 Family [ConnectX-7]", 1, true, nil, cdbm.InfiniBandInterfaceStatusDeleting, false)
	assert.NotNil(t, ibInterface18_2)

	ibInterface18_3 := util.TestBuildInfiniBandInterface(t, dbSession, instance18.ID, site.ID, partition1.ID, "MT2910 Family [ConnectX-7]", 2, true, nil, cdbm.InfiniBandInterfaceStatusDeleting, false)
	assert.NotNil(t, ibInterface18_3)

	for _, ibd := range []*cdbm.InfiniBandInterface{ibInterface18_1, ibInterface18_2, ibInterface18_3} {
		_, err = dbSession.DB.Exec("UPDATE infiniband_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), ibd.ID.String())
		assert.NoError(t, err)
	}

	// Instance 19 verifies that a device-less PF and VF sharing one VPC Prefix
	// reconcile independently by function identity and VF ID.
	instance19, err := instanceDAO.Create(
		ctx,
		nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-19",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site.ID,
			InstanceTypeID:           &instanceType.ID,
			VpcID:                    vpc.ID,
			MachineID:                &machine19.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusProvisioning,
			CreatedBy:                tnu.ID,
		},
	)
	assert.NoError(t, err)
	_, err = dbSession.DB.Exec(
		"UPDATE instance SET updated = ? WHERE id = ?",
		time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2),
		instance19.ID.String(),
	)
	assert.NoError(t, err)

	deviceLessFNNPhysicalInterface := util.TestBuildInterface(
		t,
		dbSession,
		&instance19.ID,
		nil,
		&vpcPrefix1.ID,
		true,
		nil,
		nil,
		nil,
		&tnu.ID,
		cdbm.InterfaceStatusPending,
	)
	assert.NotNil(t, deviceLessFNNPhysicalInterface)
	deviceLessFNNVirtualFunctionID := 5
	deviceLessFNNVirtualInterface := util.TestBuildInterface(
		t,
		dbSession,
		&instance19.ID,
		nil,
		&vpcPrefix1.ID,
		false,
		nil,
		nil,
		&deviceLessFNNVirtualFunctionID,
		&tnu.ID,
		cdbm.InterfaceStatusPending,
	)
	assert.NotNil(t, deviceLessFNNVirtualInterface)
	deviceLessFNNPhysicalMacAddress := "2F-FC-34-AE-9C-31"
	deviceLessFNNVirtualMacAddress := "2F-FC-34-AE-9C-32"

	// Build DPU Extension Services and Deployments for testing
	dpuExtensionService1 := util.TestBuildDpuExtensionService(t, dbSession, "test-dpu-ext-service-1", site, tenant, "ovs-offload", cutil.GetPtr("1"), nil, []string{}, cdbm.DpuExtensionServiceStatusReady, ipu)
	assert.NotNil(t, dpuExtensionService1)

	dpuExtensionService2 := util.TestBuildDpuExtensionService(t, dbSession, "test-dpu-ext-service-2", site, tenant, "ovs-offload", cutil.GetPtr("1"), nil, []string{}, cdbm.DpuExtensionServiceStatusReady, ipu)
	assert.NotNil(t, dpuExtensionService2)

	dpuExtensionService3 := util.TestBuildDpuExtensionService(t, dbSession, "test-dpu-ext-service-3", site, tenant, cdbm.DpuExtensionServiceServiceTypeKubernetesPod, cutil.GetPtr("1.0.0"), nil, []string{"1.0.0"}, cdbm.DpuExtensionServiceStatusReady, ipu)
	assert.NotNil(t, dpuExtensionService3)

	// Create DPU Extension Service Deployment for instance1 - will be updated to Running
	dpuExtServiceDeployment1 := util.TestBuildDpuExtensionServiceDeployment(t, dbSession, dpuExtensionService1.ID, site.ID, tenant.ID, instance1.ID, "1.0.0", cdbm.DpuExtensionServiceDeploymentStatusPending, ipu)
	assert.NotNil(t, dpuExtServiceDeployment1)

	// Create DPU Extension Service Deployment for instance1 - will be deleted (missing from inventory)
	dpuExtServiceDeployment2 := util.TestBuildDpuExtensionServiceDeployment(t, dbSession, dpuExtensionService2.ID, site.ID, tenant.ID, instance1.ID, "1.0.0", cdbm.DpuExtensionServiceDeploymentStatusRunning, ipu)
	assert.NotNil(t, dpuExtServiceDeployment2)

	// Age both deployments so inventory can update the first and delete the second.
	_, err = dbSession.DB.Exec("UPDATE dpu_extension_service_deployment SET updated = ? WHERE id IN (?, ?)", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), dpuExtServiceDeployment1.ID.String(), dpuExtServiceDeployment2.ID.String())
	assert.NoError(t, err)

	// Distinguish the recovered deployment's selection to catch joins between different services.
	recoveredServiceVpcID := uuid.NewString()
	instanceInventory := &corev1.InstanceInventory{
		NetworkSecurityGroupPropagations: []*corev1.NetworkSecurityGroupPropagationObjectStatus{
			&corev1.NetworkSecurityGroupPropagationObjectStatus{
				Id:      instance1.ID.String(),
				Status:  corev1.NetworkSecurityGroupPropagationStatus_NSG_PROP_STATUS_FULL,
				Details: cutil.GetPtr("nothing to see here"),
			},
		},
		Instances: []*corev1.Instance{
			{
				Id: &corev1.InstanceId{Value: instance1.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{
								FunctionType:     corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet1.ControllerNetworkSegmentID.String()},
							},
							{
								FunctionType:     corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
								NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet2.ControllerNetworkSegmentID.String()},
							},
						},
					},
					// InfiniBand config/status keys must align with reconcile map: controller IB partition id + device + device instance
					Infiniband: &corev1.InstanceInfinibandConfig{
						IbInterfaces: []*corev1.InstanceIBInterfaceConfig{
							{
								Device:         "MT2910 Family [ConnectX-7]",
								Vendor:         cutil.GetPtr("Mellanox Technologies"),
								DeviceInstance: 0,
								FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								IbPartitionId:  &corev1.IBPartitionId{Value: partition1.ControllerIBPartitionID.String()},
							},
							{
								Device:         "MT2910 Family [ConnectX-7]",
								Vendor:         cutil.GetPtr("Mellanox Technologies"),
								DeviceInstance: 1,
								FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								IbPartitionId:  &corev1.IBPartitionId{Value: partition1.ControllerIBPartitionID.String()},
							},
						},
					},
					DpuExtensionServices: &corev1.InstanceDpuExtensionServicesConfig{
						ServiceConfigs: []*corev1.InstanceDpuExtensionServiceConfig{
							{
								ServiceId:     dpuExtensionService1.ID.String(),
								Version:       "1.0.0",
								ServiceVpcIds: []*corev1.VpcId{{Value: vpc.ID.String()}},
							},
							{
								ServiceId:     dpuExtensionService3.ID.String(),
								Version:       "1.0.0",
								ServiceVpcIds: []*corev1.VpcId{{Value: recoveredServiceVpcID}}, // Keep this identity's selection distinct.
							},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{
								DeviceInstance:     0,
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
							{
								DeviceInstance:     1,
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
							{
								DeviceInstance:     2,
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
							{
								DeviceInstance:     3,
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
					Network: &corev1.InstanceNetworkStatus{
						Interfaces: []*corev1.InstanceInterfaceStatus{
							{
								MacAddress: &macAddress,
								Addresses:  ipAddresses,
							},
							{
								VirtualFunctionId: &vfID,
								MacAddress:        &macAddress,
								Addresses:         ipAddresses,
							},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
					Infiniband: &corev1.InstanceInfinibandStatus{
						IbInterfaces: []*corev1.InstanceIBInterfaceStatus{
							{
								PfGuid: cutil.GetPtr("1070fd0300bd43ad"),
								Guid:   cutil.GetPtr("1070fd0300bd43ad"),
							},
							{
								PfGuid: cutil.GetPtr("c470bd0300ebe2b8"),
								Guid:   cutil.GetPtr("c470bd0300ebe2b8"),
							},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
					DpuExtensionServices: &corev1.InstanceDpuExtensionServicesStatus{
						DpuExtensionServices: []*corev1.InstanceDpuExtensionServiceStatus{
							{
								ServiceId:        dpuExtensionService1.ID.String(),
								Version:          "1.0.0",
								DeploymentStatus: corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_RUNNING,
							},
							{
								ServiceId:        dpuExtensionService3.ID.String(),
								Version:          "1.0.0",
								DeploymentStatus: corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_RUNNING,
							},
						},
					},
					Nvlink: &corev1.InstanceNVLinkStatus{
						GpuStatuses: []*corev1.InstanceNVLinkGpuStatus{
							{
								GpuGuid:            cutil.GetPtr("a8f4c20500d71e9f"),
								DomainId:           &corev1.NVLinkDomainId{Value: uuid.New().String()},
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
							{
								GpuGuid:            cutil.GetPtr("b3e8d70400c52f1a"),
								DomainId:           &corev1.NVLinkDomainId{Value: uuid.New().String()},
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
							{
								GpuGuid:            cutil.GetPtr("c470bd0300ebe2b8"),
								DomainId:           &corev1.NVLinkDomainId{Value: uuid.New().String()},
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
							{
								GpuGuid:            cutil.GetPtr("d3e7d60400c52f1a"),
								DomainId:           &corev1.NVLinkDomainId{Value: uuid.New().String()},
								LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition1.ID.String()},
							},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
					Update: &corev1.InstanceUpdateStatus{
						UserApprovalReceived: false,
					},
				},
			},
			{
				Id:     &corev1.InstanceId{Value: instance5.ControllerInstanceID.String()},
				Config: &corev1.InstanceConfig{},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
				},
			},
			{
				Id:     &corev1.InstanceId{Value: instance6.ControllerInstanceID.String()},
				Config: &corev1.InstanceConfig{},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
				},
			},
			{
				Id:     &corev1.InstanceId{Value: instance7.ID.String()},
				Config: &corev1.InstanceConfig{},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
				},
			},
			{
				Id:     &corev1.InstanceId{Value: instance9.ID.String()},
				Config: &corev1.InstanceConfig{},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: instance11.ControllerInstanceID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{
								FunctionType:     corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								NetworkSegmentId: nil,
								// VPC Prefix info
								NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{
									VpcPrefixId: &corev1.VpcPrefixId{Value: vpcPrefix1.ID.String()},
								},
								Device:    cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
								IpAddress: &requestedIpAddress,
								RoutingProfile: &corev1.InstanceInterfaceRoutingProfile{
									AllowedAnycastPrefixes: []*corev1.PrefixFilterPolicyEntry{
										{Prefix: routingProfilePrefixes[0]},
										{Prefix: routingProfilePrefixes[1]},
									},
								},
							},
							{
								FunctionType:     corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
								NetworkSegmentId: nil,
								// VPC Prefix info
								NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{
									VpcPrefixId: &corev1.VpcPrefixId{Value: vpcPrefix1.ID.String()},
								},
								Device:            cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
								VirtualFunctionId: &vfID,
							},
							{
								FunctionType:     corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								NetworkSegmentId: nil,
								// VPC Prefix info
								NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{
									VpcPrefixId: &corev1.VpcPrefixId{Value: vpcPrefix1.ID.String()},
								},
								Device:         cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
								DeviceInstance: 1,
							},
							{
								FunctionType:     corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
								NetworkSegmentId: nil,
								// VPC Prefix info
								NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{
									VpcPrefixId: &corev1.VpcPrefixId{Value: vpcPrefix1.ID.String()},
								},
								Device:            cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
								DeviceInstance:    1,
								VirtualFunctionId: &vfID,
							},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
					Network: &corev1.InstanceNetworkStatus{
						Interfaces: []*corev1.InstanceInterfaceStatus{
							{
								MacAddress: &macAddress,
								Addresses:  ipAddresses,
								Device:     cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
							},
							{
								MacAddress:        &macAddress,
								Addresses:         ipAddresses,
								Device:            cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
								VirtualFunctionId: &vfID,
							},
							{
								VirtualFunctionId: nil,
								MacAddress:        &macAddress,
								Addresses:         ipAddresses,
								Device:            cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
								DeviceInstance:    1,
							},
							{
								MacAddress:        &macAddress,
								Addresses:         ipAddresses,
								Device:            cutil.GetPtr("MT43244 BlueField-3 integrated ConnectX-7 network controller"),
								DeviceInstance:    1,
								VirtualFunctionId: &vfID,
							},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
					Update: &corev1.InstanceUpdateStatus{
						UserApprovalReceived: false,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: instance15.ControllerInstanceID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{
								FunctionType:     corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								NetworkSegmentId: nil,
								// VPC Prefix info
								NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{
									VpcPrefixId: &corev1.VpcPrefixId{Value: vpcPrefix2.ID.String()},
								},
							},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
					Network: &corev1.InstanceNetworkStatus{
						Interfaces: []*corev1.InstanceInterfaceStatus{
							{
								VirtualFunctionId: &vfID,
								MacAddress:        &macAddress,
								Addresses:         ipAddresses,
							},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
					Update: &corev1.InstanceUpdateStatus{
						UserApprovalReceived: false,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: instance19.ControllerInstanceID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{
								FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{
									VpcPrefixId: &corev1.VpcPrefixId{Value: vpcPrefix1.ID.String()},
								},
							},
							{
								FunctionType: corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
								NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{
									VpcPrefixId: &corev1.VpcPrefixId{Value: vpcPrefix1.ID.String()},
								},
								VirtualFunctionId: cutil.GetPtr(uint32(deviceLessFNNVirtualFunctionID)),
							},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
					Network: &corev1.InstanceNetworkStatus{
						Interfaces: []*corev1.InstanceInterfaceStatus{
							{
								MacAddress: &deviceLessFNNPhysicalMacAddress,
								Addresses:  []string{"192.0.2.31"},
							},
							{
								VirtualFunctionId: cutil.GetPtr(uint32(deviceLessFNNVirtualFunctionID)),
								MacAddress:        &deviceLessFNNVirtualMacAddress,
								Addresses:         []string{"192.0.2.32"},
							},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
				},
			},
			{
				Id:     &corev1.InstanceId{Value: instance13.ID.String()},
				Config: &corev1.InstanceConfig{},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_PROVISIONING,
					},
				},
			},
			{
				Id:     &corev1.InstanceId{Value: instance14.ID.String()},
				Config: &corev1.InstanceConfig{},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
				},
			},
			{
				Id:               &corev1.InstanceId{Value: instance16.ControllerInstanceID.String()},
				Config:           &corev1.InstanceConfig{},
				TpmEkCertificate: &tpmEKCertBase64,
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
				},
			},
			{
				Id:               &corev1.InstanceId{Value: instance17.ControllerInstanceID.String()},
				Config:           &corev1.InstanceConfig{},
				TpmEkCertificate: &tpmEKCertBase64,
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: instance18.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{
								FunctionType:     corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
								NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet1.ControllerNetworkSegmentID.String()},
							},
							{
								FunctionType:     corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
								NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet2.ControllerNetworkSegmentID.String()},
							},
						},
					},
					Infiniband: nil,
				},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{
						State: corev1.TenantState_READY,
					},
					Network: &corev1.InstanceNetworkStatus{
						Interfaces: []*corev1.InstanceInterfaceStatus{
							{
								MacAddress: &macAddress,
								Addresses:  ipAddresses,
							},
							{
								VirtualFunctionId: &vfID,
								MacAddress:        &macAddress,
								Addresses:         ipAddresses,
							},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
					Infiniband: nil,
					Update: &corev1.InstanceUpdateStatus{
						UserApprovalReceived: false,
					},
				},
			},
		},
	}

	site2 := util.TestBuildSite(t, dbSession, ip, "test-site-2", cdbm.SiteStatusRegistered, nil, ipu)
	vpc2 := util.TestBuildVpc(t, dbSession, ip, site2, tenant, "test-vpc-2")

	// Build another 38 Machines for pagination
	pageMachines := []*cdbm.Machine{}
	for i := 0; i < 38; i++ {
		machine := util.TestBuildMachine(t, dbSession, ip.ID, site2.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
		pageMachines = append(pageMachines, machine)
	}

	allocation2 := util.TestBuildAllocation(t, dbSession, ip, tenant, site2, "test-allocation-2")
	instanceType2 := util.TestBuildInstanceType(t, dbSession, ip, site, "test-instance-type-2")
	_ = util.TestBuildAllocationContraints(t, dbSession, allocation2, cdbm.AllocationResourceTypeInstanceType, instanceType2.ID, cdbm.AllocationConstraintTypeReserved, 38, ipu)

	// Build Instance inventory that is paginated
	// Generate data for 34 Instances reported from Site Agent while Cloud has 38 Instances
	pagedIns := []*cdbm.Instance{}
	pagedInvIds := []string{}
	labels := map[string]string{}
	for i := 0; i < 38; i++ {

		// Making labels mismatch
		if i == 1 {
			labels = map[string]string{
				"west1": "gpu",
			}
		}

		ins, err := instanceDAO.Create(
			ctx, nil,
			cdbm.InstanceCreateInput{
				Name:                     fmt.Sprintf("Test Instance %d", i),
				Description:              cutil.GetPtr("Test description"),
				TenantID:                 tenant.ID,
				InfrastructureProviderID: ip.ID,
				SiteID:                   site2.ID,
				InstanceTypeID:           &instanceType2.ID,
				VpcID:                    vpc2.ID,
				MachineID:                &pageMachines[i].ID,
				ControllerInstanceID:     cutil.GetPtr(uuid.New()),
				Hostname:                 cutil.GetPtr("test.com"),
				OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
				IpxeScript:               cutil.GetPtr("ipxe"),
				AlwaysBootWithCustomIpxe: true,
				UserData:                 cutil.GetPtr("userdata"),
				Labels:                   labels,
				Status:                   cdbm.InstanceStatusReady,
				CreatedBy:                tnu.ID,
			},
		)

		assert.NoError(t, err)
		// Update creation timestamp to be earlier than inventory processing interval
		_, err = dbSession.DB.Exec("UPDATE instance SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), ins.ID.String())
		assert.NoError(t, err)

		// Update updated timestamp to be earlier than inventory processing interval
		_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), ins.ID.String())
		assert.NoError(t, err)

		pagedIns = append(pagedIns, ins)
		pagedInvIds = append(pagedInvIds, ins.ControllerInstanceID.String())
	}

	pagedCtrlIns := []*corev1.Instance{}
	for i := 0; i < 34; i++ {
		ctrlIns := &corev1.Instance{
			Id:     &corev1.InstanceId{Value: pagedInvIds[i]},
			Config: &corev1.InstanceConfig{},
			Status: &corev1.InstanceStatus{
				Tenant: &corev1.InstanceTenantStatus{
					State: corev1.TenantState_READY,
				},
			},
		}

		if i == 1 {
			ctrlIns.Metadata = &corev1.Metadata{
				Name:        "Test Instance 1",
				Description: "Test description",
				Labels: []*corev1.Label{
					{
						Key:   "west1",
						Value: cutil.GetPtr("gpu1"),
					},
				},
			}
		}
		pagedCtrlIns = append(pagedCtrlIns, ctrlIns)
	}

	site3 := util.TestBuildSite(t, dbSession, ip, "test-site-3", cdbm.SiteStatusRegistered, nil, ipu)
	vpc3 := util.TestBuildVpc(t, dbSession, ip, site3, tenant, "test-vpc-3")

	machine12 := util.TestBuildMachine(t, dbSession, ip.ID, site2.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)

	allocation3 := util.TestBuildAllocation(t, dbSession, ip, tenant, site3, "test-allocation-3")
	instanceType3 := util.TestBuildInstanceType(t, dbSession, ip, site, "test-instance-type-3")
	_ = util.TestBuildAllocationContraints(t, dbSession, allocation3, cdbm.AllocationResourceTypeInstanceType, instanceType3.ID, cdbm.AllocationConstraintTypeReserved, 1, ipu)

	instance12, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-12",
			Description:              cutil.GetPtr("Test description"),
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site3.ID,
			InstanceTypeID:           &instanceType3.ID,
			VpcID:                    vpc3.ID,
			MachineID:                &machine12.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Hostname:                 cutil.GetPtr("test.com"),
			OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
			IpxeScript:               cutil.GetPtr("ipxe"),
			AlwaysBootWithCustomIpxe: true,
			UserData:                 cutil.GetPtr("userdata"),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusTerminating,
			CreatedBy:                tnu.ID,
		},
	)
	assert.NoError(t, err)
	// Update creation timestamp to be earlier than inventory processing interval
	_, err = dbSession.DB.Exec("UPDATE instance SET created = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), instance12.ID.String())
	assert.NoError(t, err)

	// Created within the inventory interval, so the Site's inventory can predate it
	recentTerminatingInstance, err := instanceDAO.Create(
		ctx, nil,
		cdbm.InstanceCreateInput{
			Name:                     "test-instance-recent-terminating",
			TenantID:                 tenant.ID,
			InfrastructureProviderID: ip.ID,
			SiteID:                   site3.ID,
			InstanceTypeID:           &instanceType3.ID,
			VpcID:                    vpc3.ID,
			ControllerInstanceID:     cutil.GetPtr(uuid.New()),
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusTerminating,
			CreatedBy:                tnu.ID,
		},
	)
	assert.NoError(t, err)

	// --- Site 4: NVLink Interface deletion strategy test scenarios ---
	site4 := util.TestBuildSite(t, dbSession, ip, "test-site-4", cdbm.SiteStatusRegistered, nil, ipu)
	vpc4 := util.TestBuildVpc(t, dbSession, ip, site4, tenant, "test-vpc-4")
	subnet4 := util.TestBuildSubnet(t, dbSession, tenant, vpc4, "testSubnet-4", cdbm.SubnetStatusPending, cutil.GetPtr(uuid.New()))

	nvllPartition4 := util.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvlinklpartition-4", nil, site4, tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)

	gpuGuidDel1 := "gpu-guid-nvlink-del-1"
	gpuGuidDel2 := "gpu-guid-nvlink-del-2"
	gpuGuidDel3 := "gpu-guid-nvlink-del-3"
	gpuGuidDel4 := "gpu-guid-nvlink-del-4"
	gpuGuidDel5 := "gpu-guid-nvlink-del-5"

	// Instance A: Site reports only GPU 1, so inventory deletes the aged GPU 0 binding and marks GPU 1 Ready.
	machineNvlA := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstA, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-A", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlA.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstA.ID.String())
	assert.NoError(t, err)
	_ = util.TestBuildInterface(t, dbSession, &nvlinkDelInstA.ID, &subnet4.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)

	nvlifcDelA1 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstA.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 0, cutil.GetPtr(gpuGuidDel1), nil, cdbm.NVLinkInterfaceStatusDeleting)
	_, err = dbSession.DB.Exec("UPDATE nvlink_interface SET updated = ? WHERE id = ?", time.Now().Add(-2*cutil.DefaultInventoryReceiptInterval), nvlifcDelA1.ID)
	require.NoError(t, err)

	nvlifcDelA2 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstA.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 1, cutil.GetPtr(gpuGuidDel2), nil, cdbm.NVLinkInterfaceStatusPending)
	assert.NotNil(t, nvlifcDelA2)

	// Instance B: inventory removes the old partition assignment and the Deleting duplicate of the current binding.
	machineNvlB := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstB, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-B", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlB.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstB.ID.String())
	assert.NoError(t, err)
	_ = util.TestBuildInterface(t, dbSession, &nvlinkDelInstB.ID, &subnet4.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)

	intermediatePartition := util.TestBuildNVLinkLogicalPartition(t, dbSession, "nvlink-intermediate", nil, site4, tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)
	nvlifcDelB1 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstB.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 1, cutil.GetPtr(gpuGuidDel3), nil, cdbm.NVLinkInterfaceStatusDeleting)
	retiredIntermediate := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstB.ID, site4.ID, intermediatePartition.ID, nil, 1, nil, nil, cdbm.NVLinkInterfaceStatusDeleting)
	_, err = dbSession.DB.Exec("UPDATE nvlink_interface SET updated = ? WHERE instance_id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstB.ID)
	require.NoError(t, err)

	nvlifcDelB2 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstB.ID, site4.ID, nvllPartition4.ID, nil, 1, nil, nil, cdbm.NVLinkInterfaceStatusPending)

	// Instance C: Last deleting NVLink Interface, Site won't report GPUConfig or Status, should be deleted
	machineNvlC := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstC, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-C", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlC.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstC.ID.String())
	assert.NoError(t, err)
	_ = util.TestBuildInterface(t, dbSession, &nvlinkDelInstC.ID, &subnet4.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)

	nvlifcDelC1 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstC.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 0, cutil.GetPtr(gpuGuidDel4), nil, cdbm.NVLinkInterfaceStatusDeleting)
	_, err = dbSession.DB.Exec("UPDATE nvlink_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlifcDelC1.ID.String())
	assert.NoError(t, err)
	nvlifcDelC1.Instance = nvlinkDelInstC

	// Instance D: Deleting NVLink Interface with stale inventory (recently updated, should NOT be deleted)
	machineNvlD := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstD, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-D", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlD.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstD.ID.String())
	assert.NoError(t, err)
	_ = util.TestBuildInterface(t, dbSession, &nvlinkDelInstD.ID, &subnet4.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)

	// NVLink Interface D1: NOT setting updated to old time - Instance stale guard should block deletion
	nvlifcDelD1 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstD.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 0, cutil.GetPtr(gpuGuidDel5), nil, cdbm.NVLinkInterfaceStatusDeleting)
	assert.NotNil(t, nvlifcDelD1)
	nvlifcDelD1.Instance = nvlinkDelInstD

	// Instance E: Deleting NVLink Interface when configs are NOT synced (should NOT be deleted)
	machineNvlE := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstE, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-E", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlE.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstE.ID.String())
	assert.NoError(t, err)
	_ = util.TestBuildInterface(t, dbSession, &nvlinkDelInstE.ID, &subnet4.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)

	nvlifcDelE1 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstE.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 0, cutil.GetPtr(gpuGuidDel1), nil, cdbm.NVLinkInterfaceStatusDeleting)
	_, err = dbSession.DB.Exec("UPDATE nvlink_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlifcDelE1.ID.String())
	assert.NoError(t, err)
	nvlifcDelE1.Instance = nvlinkDelInstE

	// Instance F: the Site reports only GPU 1, which REST does not have, while the aged GPU 0
	// binding is Deleting. Recovery and retirement must both complete in the same pass.
	machineNvlF := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstF, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-F", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlF.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstF.ID.String())
	assert.NoError(t, err)
	_ = util.TestBuildInterface(t, dbSession, &nvlinkDelInstF.ID, &subnet4.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	nvlifcDelF1 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstF.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 0, nil, nil, cdbm.NVLinkInterfaceStatusDeleting)
	_, err = dbSession.DB.Exec("UPDATE nvlink_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlifcDelF1.ID.String())
	require.NoError(t, err)

	// Instance G: the Site reports a GPU config without NVLink status, so the recovered binding stays
	// Pending and the aged Deleting binding for GPU 1 is kept until the Site confirms the config.
	machineNvlG := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstG, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-G", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlG.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstG.ID.String())
	assert.NoError(t, err)
	_ = util.TestBuildInterface(t, dbSession, &nvlinkDelInstG.ID, &subnet4.ID, nil, true, nil, nil, nil, &tnu.ID, cdbm.InterfaceStatusPending)
	nvlifcDelG1 := util.TestBuildNVLinkInterface(t, dbSession, nvlinkDelInstG.ID, site4.ID, nvllPartition4.ID, cutil.GetPtr(""), 1, nil, nil, cdbm.NVLinkInterfaceStatusDeleting)
	_, err = dbSession.DB.Exec("UPDATE nvlink_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlifcDelG1.ID.String())
	require.NoError(t, err)

	// Instance H: the Site reports NVLink config without NVLink status.
	machineNvlH := util.TestBuildMachine(t, dbSession, ip.ID, site4.ID, nil, cutil.GetPtr(true), cdbm.MachineStatusReady)
	nvlinkDelInstH, err := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "test-instance-nvlink-H", TenantID: tenant.ID, InfrastructureProviderID: ip.ID, SiteID: site4.ID,
		InstanceTypeID: &instanceType.ID, VpcID: vpc4.ID, MachineID: &machineNvlH.ID, ControllerInstanceID: cutil.GetPtr(uuid.New()),
		Hostname: cutil.GetPtr("test.com"), OperatingSystemID: cutil.GetPtr(operatingSystem.ID),
		Labels: map[string]string{}, Status: cdbm.InstanceStatusProvisioning, CreatedBy: tnu.ID,
	})
	assert.Nil(t, err)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), nvlinkDelInstH.ID.String())
	assert.NoError(t, err)

	gpuGuidRecovered := "gpu-guid-nvlink-recovered"

	nvlinkDelMacAddress := "2F-FC-34-AE-9C-2B"
	nvlinkDelInventory := &corev1.InstanceInventory{
		Instances: []*corev1.Instance{
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstA.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet4.ControllerNetworkSegmentID.String()}},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{DeviceInstance: 1, LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{Interfaces: []*corev1.InstanceInterfaceStatus{{MacAddress: &nvlinkDelMacAddress}}, ConfigsSynced: corev1.SyncState_SYNCED},
					Nvlink: &corev1.InstanceNVLinkStatus{
						GpuStatuses: []*corev1.InstanceNVLinkGpuStatus{
							{GpuGuid: cutil.GetPtr(gpuGuidDel2), LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstB.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet4.ControllerNetworkSegmentID.String()}},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{DeviceInstance: 1, LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{Interfaces: []*corev1.InstanceInterfaceStatus{{MacAddress: &nvlinkDelMacAddress}}, ConfigsSynced: corev1.SyncState_SYNCED},
					Nvlink: &corev1.InstanceNVLinkStatus{
						GpuStatuses: []*corev1.InstanceNVLinkGpuStatus{
							{GpuGuid: cutil.GetPtr(gpuGuidDel3), LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstC.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet4.ControllerNetworkSegmentID.String()}},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{},
				},
				Status: &corev1.InstanceStatus{
					Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{Interfaces: []*corev1.InstanceInterfaceStatus{{MacAddress: &nvlinkDelMacAddress}}, ConfigsSynced: corev1.SyncState_SYNCED},
					Nvlink:  &corev1.InstanceNVLinkStatus{},
				},
			},
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstD.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet4.ControllerNetworkSegmentID.String()}},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{DeviceInstance: 0, LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{Interfaces: []*corev1.InstanceInterfaceStatus{{MacAddress: &nvlinkDelMacAddress}}, ConfigsSynced: corev1.SyncState_SYNCED},
					Nvlink: &corev1.InstanceNVLinkStatus{
						GpuStatuses:   []*corev1.InstanceNVLinkGpuStatus{},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstE.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet4.ControllerNetworkSegmentID.String()}},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{DeviceInstance: 0, LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{Interfaces: []*corev1.InstanceInterfaceStatus{{MacAddress: &nvlinkDelMacAddress}}, ConfigsSynced: corev1.SyncState_SYNCED},
					Nvlink: &corev1.InstanceNVLinkStatus{
						GpuStatuses:   []*corev1.InstanceNVLinkGpuStatus{},
						ConfigsSynced: corev1.SyncState_PENDING,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstF.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet4.ControllerNetworkSegmentID.String()}},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{DeviceInstance: 1, LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{Interfaces: []*corev1.InstanceInterfaceStatus{{MacAddress: &nvlinkDelMacAddress}}, ConfigsSynced: corev1.SyncState_SYNCED},
					Nvlink: &corev1.InstanceNVLinkStatus{
						GpuStatuses: []*corev1.InstanceNVLinkGpuStatus{
							{GpuGuid: cutil.GetPtr(gpuGuidRecovered), LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
						ConfigsSynced: corev1.SyncState_SYNCED,
					},
				},
			},
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstG.ID.String()},
				Config: &corev1.InstanceConfig{
					Network: &corev1.InstanceNetworkConfig{
						Interfaces: []*corev1.InstanceInterfaceConfig{
							{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkSegmentId: &corev1.NetworkSegmentId{Value: subnet4.ControllerNetworkSegmentID.String()}},
						},
					},
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{DeviceInstance: 0, LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
					},
				},
				Status: &corev1.InstanceStatus{
					Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{Interfaces: []*corev1.InstanceInterfaceStatus{{MacAddress: &nvlinkDelMacAddress}}, ConfigsSynced: corev1.SyncState_SYNCED},
				},
			},
			{
				Id: &corev1.InstanceId{Value: nvlinkDelInstH.ID.String()},
				Config: &corev1.InstanceConfig{
					Nvlink: &corev1.InstanceNVLinkConfig{
						GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{
							{DeviceInstance: 0, LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: nvllPartition4.ID.String()}},
						},
					},
				},
				Status: &corev1.InstanceStatus{},
			},
		},
	}

	tSiteClientPool := testTemporalSiteClientPool(t)
	assert.NotNil(t, tSiteClientPool)

	ifcDAO := cdbm.NewInterfaceDAO(dbSession)
	ibifcDAO := cdbm.NewInfiniBandInterfaceDAO(dbSession)
	nvifcDAO := cdbm.NewNVLinkInterfaceDAO(dbSession)
	mDAO := cdbm.NewMachineDAO(dbSession)
	skgiaDAO := cdbm.NewSSHKeyGroupInstanceAssociationDAO(dbSession)

	// Mock UpdateInstance workflow from site-agent
	wrun := &tmocks.WorkflowRun{}
	wid := "test-workflow-id"
	wrun.On("GetID").Return(wid)

	workflowOptions1 := client.StartWorkflowOptions{
		ID:        "site-instance-update-metadata-" + instance1.ID.String(),
		TaskQueue: queue.SiteTaskQueue,
	}

	workflowOptions2 := client.StartWorkflowOptions{
		ID:        "site-instance-update-metadata-" + pagedIns[1].ID.String(),
		TaskQueue: queue.SiteTaskQueue,
	}

	mtc1 := &tmocks.Client{}
	mtc1.Mock.On("ExecuteWorkflow", context.Background(), workflowOptions1, "UpdateInstance",
		mock.Anything).Return(wrun, nil)

	mtc3 := &tmocks.Client{}
	mtc3.Mock.On("ExecuteWorkflow", context.Background(), workflowOptions2, "UpdateInstance",
		mock.Anything).Return(wrun, nil)

	mtc4 := &tmocks.Client{}

	// Site 5: Interfaces the Site reports, recovered or matched during inventory reconciliation.
	ifcRecovery := newInterfaceRecoveryFixture(t, ctx, dbSession)
	recoveryMac := "02:00:00:00:00:01"
	segmentInterfaceConfig := &corev1.InstanceInterfaceConfig{
		FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
		NetworkDetails: &corev1.InstanceInterfaceConfig_SegmentId{SegmentId: &corev1.NetworkSegmentId{Value: ifcRecovery.segmentID.String()}},
	}
	vpcSelectionConfig := func(functionType corev1.InterfaceFunctionType) *corev1.InstanceInterfaceConfig {
		return &corev1.InstanceInterfaceConfig{
			FunctionType: functionType,
			NetworkDetails: &corev1.InstanceInterfaceConfig_Vpc{Vpc: &corev1.InstanceInterfaceVpcSelection{
				VpcId:      &corev1.VpcId{Value: ifcRecovery.vpc.ControllerVpcID.String()},
				FamilyMode: corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_IPV4_ONLY,
			}},
		}
	}
	// Recovery skips a config with an IPv6 interface configuration, so only the reconciliation
	// map can match the Interfaces these configs select.
	vpcPrefixConfigWithoutRecovery := func(functionType corev1.InterfaceFunctionType, device *string) *corev1.InstanceInterfaceConfig {
		return &corev1.InstanceInterfaceConfig{
			FunctionType:        functionType,
			NetworkDetails:      &corev1.InstanceInterfaceConfig_VpcPrefixId{VpcPrefixId: &corev1.VpcPrefixId{Value: ifcRecovery.vpcPrefix.ID.String()}},
			Device:              device,
			Ipv6InterfaceConfig: &corev1.InstanceInterfaceIpv6Config{},
		}
	}

	// A Subnet Interface REST does not have.
	ifcRecoverSubnetInst := ifcRecovery.addInstance(t, ctx, dbSession, "test-instance-recover-subnet")
	// Device-less VPC selections that share a VPC have no key that identifies either alone.
	ifcRecoverSharedVpcInst := ifcRecovery.addInstance(t, ctx, dbSession, "test-instance-recover-shared-vpc")
	// A device-bound virtual function whose ID Core allocated, so its config has none.
	ifcCoreAllocatedVfInst := ifcRecovery.addInstance(t, ctx, dbSession, "test-instance-core-allocated-vf")
	ifcCoreAllocatedVf, err := ifcDAO.Create(ctx, nil, cdbm.InterfaceCreateInput{
		InstanceID: ifcCoreAllocatedVfInst.ID, VpcPrefixID: &ifcRecovery.vpcPrefix.ID, Device: cutil.GetPtr("BlueField"),
		DeviceInstance: cutil.GetPtr(0), VirtualFunctionID: cutil.GetPtr(3), Status: cdbm.InterfaceStatusPending, CreatedBy: ifcRecovery.user.ID,
	})
	require.NoError(t, err)
	// A device-less VPC Prefix Interface whose device an earlier status reported.
	ifcObservedDeviceInst := ifcRecovery.addInstance(t, ctx, dbSession, "test-instance-observed-device")
	ifcObservedDevice, err := ifcDAO.Create(ctx, nil, cdbm.InterfaceCreateInput{
		InstanceID: ifcObservedDeviceInst.ID, VpcPrefixID: &ifcRecovery.vpcPrefix.ID, IsPhysical: true, Device: cutil.GetPtr("BlueField"),
		DeviceInstance: cutil.GetPtr(0), Status: cdbm.InterfaceStatusPending, CreatedBy: ifcRecovery.user.ID,
	})
	require.NoError(t, err)
	// Device-less VPC Prefix Interfaces REST stores without the virtual function ID Core allocates.
	addUnassignedVf := func(instance *cdbm.Instance) *cdbm.Interface {
		ifc, cerr := ifcDAO.Create(ctx, nil, cdbm.InterfaceCreateInput{
			InstanceID: instance.ID, VpcPrefixID: &ifcRecovery.vpcPrefix.ID, Status: cdbm.InterfaceStatusPending, CreatedBy: ifcRecovery.user.ID,
		})
		require.NoError(t, cerr)
		return ifc
	}
	ifcUnassignedVfInst := ifcRecovery.addInstance(t, ctx, dbSession, "test-instance-unassigned-vf")
	ifcUnassignedVfPhysical, err := ifcDAO.Create(ctx, nil, cdbm.InterfaceCreateInput{
		InstanceID: ifcUnassignedVfInst.ID, VpcPrefixID: &ifcRecovery.vpcPrefix.ID, IsPhysical: true, Status: cdbm.InterfaceStatusPending, CreatedBy: ifcRecovery.user.ID,
	})
	require.NoError(t, err)
	ifcUnassignedVf := addUnassignedVf(ifcUnassignedVfInst)
	// Two such Interfaces have no reported ID that identifies either alone.
	ifcAmbiguousVfInst := ifcRecovery.addInstance(t, ctx, dbSession, "test-instance-ambiguous-vf")
	addUnassignedVf(ifcAmbiguousVfInst)
	addUnassignedVf(ifcAmbiguousVfInst)
	vpcPrefixFunctionConfig := func(functionType corev1.InterfaceFunctionType, virtualFunctionID *uint32) *corev1.InstanceInterfaceConfig {
		return &corev1.InstanceInterfaceConfig{
			FunctionType:      functionType,
			NetworkDetails:    &corev1.InstanceInterfaceConfig_VpcPrefixId{VpcPrefixId: &corev1.VpcPrefixId{Value: ifcRecovery.vpcPrefix.ID.String()}},
			VirtualFunctionId: virtualFunctionID,
		}
	}
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE site_id = ?", time.Now().Add(-2*cutil.DefaultInventoryReceiptInterval), ifcRecovery.site.ID)
	require.NoError(t, err)

	recoveryInstance := func(instance *cdbm.Instance, configs []*corev1.InstanceInterfaceConfig, statuses []*corev1.InstanceInterfaceStatus) *corev1.Instance {
		return &corev1.Instance{
			Id:     &corev1.InstanceId{Value: instance.ID.String()},
			Config: &corev1.InstanceConfig{Network: &corev1.InstanceNetworkConfig{Interfaces: configs}},
			Status: &corev1.InstanceStatus{
				Tenant:  &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
				Network: &corev1.InstanceNetworkStatus{ConfigsSynced: corev1.SyncState_SYNCED, Interfaces: statuses},
			},
		}
	}
	ifcRecoveryInventory := &corev1.InstanceInventory{Instances: []*corev1.Instance{
		recoveryInstance(ifcRecoverSubnetInst,
			[]*corev1.InstanceInterfaceConfig{segmentInterfaceConfig},
			[]*corev1.InstanceInterfaceStatus{{MacAddress: &recoveryMac}}),
		recoveryInstance(ifcRecoverSharedVpcInst,
			[]*corev1.InstanceInterfaceConfig{
				vpcSelectionConfig(corev1.InterfaceFunctionType_PHYSICAL_FUNCTION),
				vpcSelectionConfig(corev1.InterfaceFunctionType_VIRTUAL_FUNCTION),
			},
			[]*corev1.InstanceInterfaceStatus{{MacAddress: &recoveryMac}, {MacAddress: &recoveryMac}}),
		recoveryInstance(ifcCoreAllocatedVfInst,
			[]*corev1.InstanceInterfaceConfig{vpcPrefixConfigWithoutRecovery(corev1.InterfaceFunctionType_VIRTUAL_FUNCTION, cutil.GetPtr("BlueField"))},
			[]*corev1.InstanceInterfaceStatus{{MacAddress: &recoveryMac, Device: cutil.GetPtr("BlueField"), VirtualFunctionId: cutil.GetPtr(uint32(3))}}),
		recoveryInstance(ifcObservedDeviceInst,
			[]*corev1.InstanceInterfaceConfig{vpcPrefixConfigWithoutRecovery(corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, nil)},
			[]*corev1.InstanceInterfaceStatus{{MacAddress: &recoveryMac, Device: cutil.GetPtr("BlueField")}}),
		recoveryInstance(ifcUnassignedVfInst,
			[]*corev1.InstanceInterfaceConfig{
				vpcPrefixFunctionConfig(corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, nil),
				vpcPrefixFunctionConfig(corev1.InterfaceFunctionType_VIRTUAL_FUNCTION, cutil.GetPtr(uint32(0))),
			},
			[]*corev1.InstanceInterfaceStatus{{MacAddress: &recoveryMac}, {MacAddress: &recoveryMac, VirtualFunctionId: cutil.GetPtr(uint32(0))}}),
		recoveryInstance(ifcAmbiguousVfInst,
			[]*corev1.InstanceInterfaceConfig{
				vpcPrefixFunctionConfig(corev1.InterfaceFunctionType_VIRTUAL_FUNCTION, cutil.GetPtr(uint32(0))),
				vpcPrefixFunctionConfig(corev1.InterfaceFunctionType_VIRTUAL_FUNCTION, cutil.GetPtr(uint32(1))),
			},
			[]*corev1.InstanceInterfaceStatus{
				{MacAddress: &recoveryMac, VirtualFunctionId: cutil.GetPtr(uint32(0))},
				{MacAddress: &recoveryMac, VirtualFunctionId: cutil.GetPtr(uint32(1))},
			}),
	}}
	// reconciledToReady checks that the Site's status reached the Interface.
	reconciledToReady := func(want *cdbm.Interface) func(*testing.T, []cdbm.Interface) {
		return func(t *testing.T, interfaces []cdbm.Interface) {
			require.Len(t, interfaces, 1)
			if want != nil {
				assert.Equal(t, want.ID, interfaces[0].ID)
			}
			assert.Equal(t, cdbm.InterfaceStatusReady, interfaces[0].Status)
			assert.Equal(t, &recoveryMac, interfaces[0].MacAddress)
		}
	}

	assert.NotNil(t, tSiteClientPool)

	wtc := &tmocks.Client{}

	cfg := config.GetTestConfig()

	type recoveredNVLinkInterface struct {
		instanceID     uuid.UUID
		deviceInstance int
		status         string
		gpuGUID        *string
	}

	// Use a separate Site so these focused inventory cases cannot alter the earlier fixtures.
	serviceVpcSite := util.TestBuildSite(t, dbSession, ip, "service-vpc-site", cdbm.SiteStatusRegistered, nil, ipu)
	serviceVpc := util.TestBuildVpc(t, dbSession, ip, serviceVpcSite, tenant, "service-vpc")
	serviceVpcService := util.TestBuildDpuExtensionService(t, dbSession, "service-vpc-service", serviceVpcSite, tenant, cdbm.DpuExtensionServiceServiceTypeDpfHelmChart, cutil.GetPtr("1.0.0"), nil, []string{"1.0.0"}, cdbm.DpuExtensionServiceStatusReady, ipu)
	var serviceVpcReports []*corev1.InstanceInventory
	var serviceVpcDeployments []*cdbm.DpuExtensionServiceDeployment
	for _, deploymentCase := range []struct {
		terminating bool
		recent      bool
	}{
		// A Running report must replace a different selection without a status change.
		{},
		// An older deployment remains eligible for a reported termination update.
		{terminating: true},
		// A recent Pending write models accepted reattachment before this terminating report is processed.
		{terminating: true, recent: true},
	} {
		// Keep ordinary cases Running so active inventory must update the selection alone.
		instance, createErr := instanceDAO.Create(ctx, nil, cdbm.InstanceCreateInput{
			Name: uuid.NewString(), TenantID: tenant.ID, InfrastructureProviderID: ip.ID,
			SiteID: serviceVpcSite.ID, VpcID: serviceVpc.ID, Status: cdbm.InstanceStatusReady, CreatedBy: tnu.ID,
		})
		require.NoError(t, createErr)
		storedSelection := cdbm.DpuExtensionServiceVpcIDs{uuid.NewString()}
		storedStatus := cdbm.DpuExtensionServiceDeploymentStatusRunning
		reportedConfig := &corev1.InstanceDpuExtensionServicesConfig{ServiceConfigs: []*corev1.InstanceDpuExtensionServiceConfig{{
			ServiceId: serviceVpcService.ID.String(), Version: "1.0.0", ServiceVpcIds: []*corev1.VpcId{{Value: serviceVpc.ID.String()}},
		}}}
		reportedStatus := corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_RUNNING
		if deploymentCase.terminating {
			// Core retains status during cleanup after removing the active config entry.
			storedSelection = cdbm.DpuExtensionServiceVpcIDs{serviceVpc.ID.String()}
			reportedConfig = nil
			reportedStatus = corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_TERMINATING
		}
		if deploymentCase.recent {
			// Preserve Pending as the local reattachment intent that stale termination must not replace.
			storedStatus = cdbm.DpuExtensionServiceDeploymentStatusPending
		}
		deployment, createErr := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession).Create(ctx, nil, cdbm.DpuExtensionServiceDeploymentCreateInput{
			SiteID: serviceVpcSite.ID, TenantID: tenant.ID, InstanceID: instance.ID,
			DpuExtensionServiceID: serviceVpcService.ID, Version: "1.0.0", ServiceVpcIDs: storedSelection,
			Status: storedStatus, CreatedBy: tnu.ID,
		})
		require.NoError(t, createErr)
		// Age the Instance so its freshness check cannot hide deployment-specific protection.
		oldTimestamp := time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval) * 2)
		_, ageErr := dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", oldTimestamp, instance.ID)
		require.NoError(t, ageErr)
		if !deploymentCase.recent {
			// Older writes remain eligible for inventory reconciliation.
			_, ageErr = dbSession.DB.Exec("UPDATE dpu_extension_service_deployment SET updated = ? WHERE id = ?", oldTimestamp, deployment.ID)
			require.NoError(t, ageErr)
		}
		serviceVpcDeployments = append(serviceVpcDeployments, deployment)
		serviceVpcReports = append(serviceVpcReports, &corev1.InstanceInventory{
			Instances: []*corev1.Instance{{
				Id:     &corev1.InstanceId{Value: instance.ID.String()},
				Config: &corev1.InstanceConfig{DpuExtensionServices: reportedConfig},
				Status: &corev1.InstanceStatus{DpuExtensionServices: &corev1.InstanceDpuExtensionServicesStatus{DpuExtensionServices: []*corev1.InstanceDpuExtensionServiceStatus{{
					ServiceId: serviceVpcService.ID.String(), Version: "1.0.0", DeploymentStatus: reportedStatus,
				}}}},
			}},
			// An incomplete inventory page does not declare the other Instance missing.
			InventoryPage: &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2, PageSize: 25},
			Timestamp:     timestamppb.Now(), InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		})
	}

	type recoveredDpuExtensionServiceDeployment struct {
		instanceID    uuid.UUID
		serviceID     uuid.UUID
		version       string
		status        string
		serviceVpcIDs cdbm.DpuExtensionServiceVpcIDs
	}

	tests := []struct {
		name                                  string
		siteID                                uuid.UUID
		clientPoolSiteID                      string
		clientPoolClient                      *tmocks.Client
		instanceInventory                     *corev1.InstanceInventory
		updatedInstance                       *cdbm.Instance
		updatedVpcPrefixInstance              *cdbm.Instance
		updatedMultiDPUInstance               *cdbm.Instance
		nsgPropagationDetailsClearedInstances []*cdbm.Instance
		readyInstances                        []*cdbm.Instance
		deletingInstance                      *cdbm.Instance
		deletedInstances                      []*cdbm.Instance
		missingInstances                      []*cdbm.Instance
		// notMissingInstances are absent from the inventory but must keep their state, because the
		// page carried no basis for calling them missing or they may postdate the Site's inventory.
		notMissingInstances                   []*cdbm.Instance
		restoredInstance                      *cdbm.Instance
		unpairedInstances                     []*cdbm.Instance
		bootCompletedInstances                []*cdbm.Instance
		unchangedInstances                    []*cdbm.Instance
		deletingInterfaces                    []*cdbm.Interface
		readyInterfaces                       []*cdbm.Interface
		clearedRequestedIpInterfaces          []*cdbm.Interface
		clearedInlineRoutingProfileInterfaces []*cdbm.Interface
		vpcPrefixInterfaces                   []*cdbm.Interface
		multiDPUInterfaces                    []*cdbm.Interface
		deviceLessFNNPhysicalInterface        *cdbm.Interface
		deviceLessFNNVirtualInterface         *cdbm.Interface
		deletedInfiniBandInterfaces           []*cdbm.InfiniBandInterface
		readyInfiniBandInterfaces             []*cdbm.InfiniBandInterface
		serviceVpcDeployment                  *cdbm.DpuExtensionServiceDeployment
		serviceVpcDeploymentStatus            string
		updatedDpuExtServiceDeployments       []*cdbm.DpuExtensionServiceDeployment
		deletedDpuExtServiceDeployments       []*cdbm.DpuExtensionServiceDeployment
		recoveredDpuExtServiceDeployments     []recoveredDpuExtensionServiceDeployment
		// reconciledInterfaces checks each Instance's Interfaces after inventory reconciliation.
		reconciledInterfaces          map[uuid.UUID]func(t *testing.T, interfaces []cdbm.Interface)
		readyNVLinkInterfaces         []*cdbm.NVLinkInterface
		deletedNVLinkInterfaces       []*cdbm.NVLinkInterface
		deletingNVLinkInterfaces      []*cdbm.NVLinkInterface
		recoveredNVLinkInterfaces     []recoveredNVLinkInterface
		requiredMetadataUpdate        bool
		metadataInstanceUpdate        *cdbm.Instance
		tpmCertificateUpdatedInstance *cdbm.Instance
		expectErr                     bool
	}{
		{
			name:              "test Instance inventory processing error, non-existent site",
			siteID:            uuid.New(),
			instanceInventory: instanceInventory,
			expectErr:         true,
		},
		{
			name:                                  "test Instance inventory processing success including VPC prefix interfaces",
			siteID:                                site.ID,
			clientPoolSiteID:                      site.ID.String(),
			clientPoolClient:                      mtc1,
			instanceInventory:                     instanceInventory,
			updatedVpcPrefixInstance:              instance11,
			updatedInstance:                       instance1,
			deletingInstance:                      instance5,
			updatedMultiDPUInstance:               instance11,
			deletedInstances:                      []*cdbm.Instance{instance2, instance8},
			missingInstances:                      []*cdbm.Instance{instance3, instance4, instance10},
			restoredInstance:                      instance6,
			unpairedInstances:                     []*cdbm.Instance{instance7},
			bootCompletedInstances:                []*cdbm.Instance{instance9},
			unchangedInstances:                    []*cdbm.Instance{instance13, instance14},
			deletingInterfaces:                    []*cdbm.Interface{ifcvpc_deleting},
			readyInterfaces:                       []*cdbm.Interface{ifcvpc_pending},
			clearedRequestedIpInterfaces:          []*cdbm.Interface{ifcvpc_pending},
			clearedInlineRoutingProfileInterfaces: []*cdbm.Interface{ifcvpc_pending},
			deletedInfiniBandInterfaces:           []*cdbm.InfiniBandInterface{ibInterface3, ibInterface18_1, ibInterface18_2, ibInterface18_3},
			readyInfiniBandInterfaces:             []*cdbm.InfiniBandInterface{ibInterface1, ibInterface2},
			multiDPUInterfaces:                    []*cdbm.Interface{ifcvpc0, ifcvpc1, ifcvpc0_1, ifcvpc1_1},
			vpcPrefixInterfaces:                   []*cdbm.Interface{ifcvpc0, ifcvpc1, ifcvpc0_1, ifcvpc1_1},
			deviceLessFNNPhysicalInterface:        deviceLessFNNPhysicalInterface,
			deviceLessFNNVirtualInterface:         deviceLessFNNVirtualInterface,
			updatedDpuExtServiceDeployments:       []*cdbm.DpuExtensionServiceDeployment{dpuExtServiceDeployment1},
			deletedDpuExtServiceDeployments:       []*cdbm.DpuExtensionServiceDeployment{dpuExtServiceDeployment2},
			recoveredDpuExtServiceDeployments: []recoveredDpuExtensionServiceDeployment{{
				instanceID:    instance1.ID,
				serviceID:     dpuExtensionService3.ID,
				version:       "1.0.0",
				status:        cdbm.DpuExtensionServiceDeploymentStatusRunning,
				serviceVpcIDs: cdbm.DpuExtensionServiceVpcIDs{recoveredServiceVpcID},
			}},
			readyNVLinkInterfaces:         []*cdbm.NVLinkInterface{nvlinkInterface1, nvlinkInterface2},
			deletingNVLinkInterfaces:      []*cdbm.NVLinkInterface{nvlinkInterface3},
			tpmCertificateUpdatedInstance: instance16,
			expectErr:                     false,
		},
		{
			name:             "test Instance inventory processing success with nil TPM certificate update",
			siteID:           site.ID,
			clientPoolSiteID: site.ID.String(),
			clientPoolClient: mtc1,
			instanceInventory: &corev1.InstanceInventory{
				Instances: []*corev1.Instance{
					{
						Id:               &corev1.InstanceId{Value: instance17.ControllerInstanceID.String()},
						Config:           &corev1.InstanceConfig{},
						TpmEkCertificate: &tpmEKCertBase64,
						Status: &corev1.InstanceStatus{
							Tenant: &corev1.InstanceTenantStatus{
								State: corev1.TenantState_READY,
							},
						},
					},
				},
			},
			tpmCertificateUpdatedInstance: instance17,
			expectErr:                     false,
		},
		{
			name:             "test paged Instance inventory processing, empty inventory",
			siteID:           site3.ID,
			clientPoolSiteID: site3.ID.String(),
			clientPoolClient: mtc3,
			instanceInventory: &corev1.InstanceInventory{
				Instances:       []*corev1.Instance{},
				Timestamp:       timestamppb.Now(),
				InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
				InventoryPage: &corev1.InventoryPage{
					CurrentPage: 1,
					PageSize:    25,
				},
			},
			deletedInstances:    []*cdbm.Instance{instance12},
			notMissingInstances: []*cdbm.Instance{recentTerminatingInstance},
		},
		{
			name:             "test paged Instance inventory processing, first page",
			siteID:           site2.ID,
			clientPoolSiteID: site2.ID.String(),
			clientPoolClient: mtc3,
			instanceInventory: &corev1.InstanceInventory{
				Instances: pagedCtrlIns[0:10],
				Timestamp: timestamppb.Now(),
				InventoryPage: &corev1.InventoryPage{
					CurrentPage: 1,
					TotalPages:  4,
					PageSize:    10,
					TotalItems:  34,
					ItemIds:     pagedInvIds[0:34],
				},
			},
			readyInstances: pagedIns[0:34],
		},
		{
			// The Site sends the ID list on the last page alone, so a middle page gives Cloud
			// no basis to mark anything missing even though 4 of the Site's 38 Instances have
			// stopped being reported.
			name:             "test paged Instance inventory processing, middle page without item IDs",
			siteID:           site2.ID,
			clientPoolSiteID: site2.ID.String(),
			clientPoolClient: mtc3,
			instanceInventory: &corev1.InstanceInventory{
				Instances: pagedCtrlIns[10:20],
				Timestamp: timestamppb.Now(),
				InventoryPage: &corev1.InventoryPage{
					CurrentPage: 2,
					TotalPages:  4,
					PageSize:    10,
					TotalItems:  34,
				},
			},
			notMissingInstances: pagedIns[34:38],
		},
		{
			name:             "test paged Instance inventory processing, last page",
			siteID:           site2.ID,
			clientPoolSiteID: site2.ID.String(),
			clientPoolClient: mtc3,
			instanceInventory: &corev1.InstanceInventory{
				Instances: pagedCtrlIns[30:34],
				Timestamp: timestamppb.Now(),
				InventoryPage: &corev1.InventoryPage{
					CurrentPage: 4,
					TotalPages:  4,
					PageSize:    10,
					TotalItems:  34,
					ItemIds:     pagedInvIds[0:34],
				},
			},
			readyInstances:   pagedIns[0:34],
			missingInstances: pagedIns[34:38],
		},
		{
			name:             "test paged Instance inventory processing success with initiation of Instance metadata update workflow, label value mismatched",
			siteID:           site2.ID,
			clientPoolSiteID: site2.ID.String(),
			clientPoolClient: mtc3,
			instanceInventory: &corev1.InstanceInventory{
				Instances: pagedCtrlIns[0:10],
				Timestamp: timestamppb.Now(),
				InventoryPage: &corev1.InventoryPage{
					CurrentPage: 1,
					TotalPages:  4,
					PageSize:    10,
					TotalItems:  34,
					ItemIds:     pagedInvIds[0:34],
				},
			},
			readyInstances:         pagedIns[0:34],
			requiredMetadataUpdate: true,
			metadataInstanceUpdate: pagedIns[1],
		},
		{
			name:                     "test NVLink Interface deletion strategy with synced/unsynced configs and stale inventory",
			siteID:                   site4.ID,
			clientPoolSiteID:         site4.ID.String(),
			clientPoolClient:         mtc4,
			instanceInventory:        nvlinkDelInventory,
			deletedNVLinkInterfaces:  []*cdbm.NVLinkInterface{nvlifcDelA1, nvlifcDelB1, retiredIntermediate, nvlifcDelC1, nvlifcDelF1},
			readyNVLinkInterfaces:    []*cdbm.NVLinkInterface{nvlifcDelA2, nvlifcDelB2},
			deletingNVLinkInterfaces: []*cdbm.NVLinkInterface{nvlifcDelD1, nvlifcDelE1, nvlifcDelG1},
			recoveredNVLinkInterfaces: []recoveredNVLinkInterface{
				{instanceID: nvlinkDelInstF.ID, deviceInstance: 1, status: cdbm.NVLinkInterfaceStatusReady, gpuGUID: cutil.GetPtr(gpuGuidRecovered)},
				{instanceID: nvlinkDelInstG.ID, deviceInstance: 0, status: cdbm.NVLinkInterfaceStatusPending},
				{instanceID: nvlinkDelInstH.ID, deviceInstance: 0, status: cdbm.NVLinkInterfaceStatusPending},
			},
		},
		// Selection changes must persist even when deployment status is unchanged.
		{
			name:   "updates service VPC selection without a status change",
			siteID: serviceVpcSite.ID, clientPoolSiteID: serviceVpcSite.ID.String(), clientPoolClient: mtc1,
			instanceInventory: serviceVpcReports[0], serviceVpcDeployment: serviceVpcDeployments[0],
			serviceVpcDeploymentStatus: cdbm.DpuExtensionServiceDeploymentStatusRunning,
		},
		// A missing active config cannot erase a deployment that still reports termination.
		{
			name:   "preserves terminating deployment without active config",
			siteID: serviceVpcSite.ID, clientPoolSiteID: serviceVpcSite.ID.String(), clientPoolClient: mtc1,
			instanceInventory: serviceVpcReports[1], serviceVpcDeployment: serviceVpcDeployments[1],
			serviceVpcDeploymentStatus: cdbm.DpuExtensionServiceDeploymentStatusTerminating,
		},
		// A stale termination report must not overwrite recent Pending intent on the same deployment row.
		{
			name:   "preserves recent reattachment against a terminating report",
			siteID: serviceVpcSite.ID, clientPoolSiteID: serviceVpcSite.ID.String(), clientPoolClient: mtc1,
			instanceInventory: serviceVpcReports[2], serviceVpcDeployment: serviceVpcDeployments[2],
			serviceVpcDeploymentStatus: cdbm.DpuExtensionServiceDeploymentStatusPending,
		},
		{
			name:              "test Interface recovery and matching from Site inventory",
			siteID:            ifcRecovery.site.ID,
			clientPoolSiteID:  ifcRecovery.site.ID.String(),
			clientPoolClient:  &tmocks.Client{},
			instanceInventory: ifcRecoveryInventory,
			reconciledInterfaces: map[uuid.UUID]func(t *testing.T, interfaces []cdbm.Interface){
				ifcRecoverSubnetInst.ID: func(t *testing.T, interfaces []cdbm.Interface) {
					reconciledToReady(nil)(t, interfaces)
					assert.Equal(t, &ifcRecovery.subnet.ID, interfaces[0].SubnetID)
				},
				ifcRecoverSharedVpcInst.ID: func(t *testing.T, interfaces []cdbm.Interface) {
					assert.Empty(t, interfaces)
				},
				ifcCoreAllocatedVfInst.ID: reconciledToReady(ifcCoreAllocatedVf),
				ifcObservedDeviceInst.ID:  reconciledToReady(ifcObservedDevice),
				ifcUnassignedVfInst.ID: func(t *testing.T, interfaces []cdbm.Interface) {
					require.Len(t, interfaces, 2)
					for _, ifc := range interfaces {
						assert.Equal(t, cdbm.InterfaceStatusReady, ifc.Status)
						if ifc.ID == ifcUnassignedVf.ID {
							assert.Equal(t, cutil.GetPtr(0), ifc.VirtualFunctionID)
						} else {
							assert.Equal(t, ifcUnassignedVfPhysical.ID, ifc.ID)
						}
					}
				},
				ifcAmbiguousVfInst.ID: func(t *testing.T, interfaces []cdbm.Interface) {
					require.Len(t, interfaces, 2)
					for _, ifc := range interfaces {
						assert.Equal(t, cdbm.InterfaceStatusPending, ifc.Status)
						assert.Nil(t, ifc.VirtualFunctionID)
					}
				},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {

			ms := NewManageInstance(dbSession, tSiteClientPool, wtc, cfg)
			ms.siteClientPool.IDClientMap[tc.clientPoolSiteID] = tc.clientPoolClient

			_, err := ms.UpdateInstancesInDB(ctx, tc.siteID, tc.instanceInventory)
			assert.Equal(t, tc.expectErr, err != nil)

			if tc.expectErr {
				return
			}

			for _, inst := range tc.nsgPropagationDetailsClearedInstances {
				// If the VPC should not have propagation details according to the site
				// make sure the DB agrees.
				updatedInstance, _ := instanceDAO.GetByID(ctx, nil, inst.ID, nil, false)
				assert.Nil(t, updatedInstance.NetworkSecurityGroupPropagationDetails)
			}

			if tc.updatedInstance != nil {
				// Check that Instance status, Instance Subnet status and attributes were updated in DB for Instance 1
				updatedInstance, err := instanceDAO.GetByID(ctx, nil, tc.updatedInstance.ID, nil, false)
				assert.Nil(t, err)
				assert.Equal(t, cdbm.InstanceStatusReady, updatedInstance.Status)

				// Instance Interfaces
				_, totalIfcs, err := ifcDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{updatedInstance.ID}}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, 3, totalIfcs)

				ifc1, err := ifcDAO.GetByID(ctx, nil, interface1.ID, nil)
				assert.Nil(t, err)
				if ifc1.SubnetID != nil {
					assert.Equal(t, subnet1.ID, *ifc1.SubnetID)
				}
				assert.True(t, ifc1.IsPhysical)
				assert.Equal(t, macAddress, *ifc1.MacAddress)
				assert.Equal(t, ipAddresses, ifc1.IPAddresses)
				assert.Equal(t, cdbm.InterfaceStatusReady, ifc1.Status)

				ifc2, err := ifcDAO.GetByID(ctx, nil, interface2.ID, nil)
				assert.Nil(t, err)
				if ifc2.SubnetID != nil {
					assert.Equal(t, subnet2.ID, *ifc2.SubnetID)
				}
				assert.False(t, ifc2.IsPhysical)
				assert.Equal(t, int(vfID), *ifc2.VirtualFunctionID)
				assert.Equal(t, macAddress, *ifc2.MacAddress)
				assert.Equal(t, ipAddresses, ifc2.IPAddresses)
				assert.Equal(t, cdbm.InterfaceStatusReady, ifc2.Status)

				ifc3, err := ifcDAO.GetByID(ctx, nil, interface3.ID, nil)
				assert.Nil(t, err)
				assert.Equal(t, cdbm.InterfaceStatusError, ifc3.Status)

				// Instance IB Interfaces
				_, totalIbIfcs, err := ibifcDAO.GetAll(
					ctx,
					nil,
					cdbm.InfiniBandInterfaceFilterInput{
						InstanceIDs: []uuid.UUID{updatedInstance.ID},
					},
					cdbp.PageInput{},
					nil,
				)
				assert.Nil(t, err)
				assert.Equal(t, 2, totalIbIfcs)

				ibIfc1, err := ibifcDAO.GetByID(ctx, nil, ibInterface1.ID, nil)
				assert.Nil(t, err)

				assert.Equal(t, partition1.ID, ibIfc1.InfiniBandPartitionID)
				assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, ibIfc1.Status)
				assert.True(t, ibIfc1.IsPhysical)
				assert.Equal(t, tc.instanceInventory.Instances[0].Status.Infiniband.IbInterfaces[0].PfGuid, ibIfc1.PhysicalGUID)
				assert.Equal(t, tc.instanceInventory.Instances[0].Status.Infiniband.IbInterfaces[0].Guid, ibIfc1.GUID)

				ibIfc2, err := ibifcDAO.GetByID(ctx, nil, ibInterface2.ID, nil)
				assert.Nil(t, err)

				assert.Equal(t, partition1.ID, ibIfc2.InfiniBandPartitionID)
				assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, ibIfc2.Status)
				assert.True(t, ibIfc2.IsPhysical)
				assert.Equal(t, tc.instanceInventory.Instances[0].Status.Infiniband.IbInterfaces[1].PfGuid, ibIfc2.PhysicalGUID)
				assert.Equal(t, tc.instanceInventory.Instances[0].Status.Infiniband.IbInterfaces[1].Guid, ibIfc2.GUID)

				if len(tc.instanceInventory.Instances) > 0 && tc.instanceInventory.Instances[0].Status.Update != nil {
					assert.Equal(t, !tc.instanceInventory.Instances[0].Status.Update.UserApprovalReceived, updatedInstance.IsUpdatePending)
				}

				// Instance NVLink Interfaces
				_, totalNvIfcs, err := nvifcDAO.GetAll(ctx, nil, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{updatedInstance.ID}}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, 4, totalNvIfcs)

				nvIfc1, err := nvifcDAO.GetByID(ctx, nil, nvlinkInterface1.ID, nil)
				assert.Nil(t, err)
				assert.Equal(t, nvllPartition1.ID, nvIfc1.NVLinkLogicalPartitionID)
				assert.Equal(t, cdbm.NVLinkInterfaceStatusReady, nvIfc1.Status)

				nvIfc2, err := nvifcDAO.GetByID(ctx, nil, nvlinkInterface2.ID, nil)
				assert.Nil(t, err)
				assert.Equal(t, nvllPartition1.ID, nvIfc2.NVLinkLogicalPartitionID)
				assert.Equal(t, cdbm.NVLinkInterfaceStatusReady, nvIfc2.Status)
			}

			if tc.updatedVpcPrefixInstance != nil {
				// Check that Instance status, Instance VpcPrefix status and attributes were updated in DB for Instance 1
				updatedVpInstance, err := instanceDAO.GetByID(ctx, nil, tc.updatedVpcPrefixInstance.ID, nil, false)
				assert.Nil(t, err)
				assert.Equal(t, cdbm.InstanceStatusReady, updatedVpInstance.Status)

				_, totalIfcs, err := ifcDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{updatedVpInstance.ID}}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, len(tc.vpcPrefixInterfaces), totalIfcs)

				ifcvpc, err := ifcDAO.GetByID(ctx, nil, tc.vpcPrefixInterfaces[0].ID, nil)
				assert.Nil(t, err)
				if ifcvpc.VpcPrefixID != nil {
					assert.Equal(t, vpcPrefix1.ID, *ifcvpc.VpcPrefixID)
				}
				assert.True(t, ifcvpc.IsPhysical)
				require.NotNil(t, ifcvpc.RequestedIpAddress)
				assert.Equal(t, requestedIpAddress, *ifcvpc.RequestedIpAddress)
				require.NotNil(t, ifcvpc.InlineRoutingProfile)
				assert.Equal(t, routingProfilePrefixes, ifcvpc.InlineRoutingProfile.AllowedAnycastPrefixes)
				assert.Equal(t, macAddress, *ifcvpc.MacAddress)
				assert.Equal(t, ipAddresses, ifcvpc.IPAddresses)
				assert.Equal(t, cdbm.InterfaceStatusReady, ifcvpc.Status)
			}

			if tc.updatedMultiDPUInstance != nil {
				// Check that Instance status, Instance VpcPrefix status and attributes were updated in DB for Instance 1
				updatedMultiDPUInstance, err := instanceDAO.GetByID(ctx, nil, tc.updatedMultiDPUInstance.ID, nil, false)
				assert.Nil(t, err)
				assert.Equal(t, cdbm.InstanceStatusReady, updatedMultiDPUInstance.Status)

				_, totalIfcs, err := ifcDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{updatedMultiDPUInstance.ID}}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, len(tc.multiDPUInterfaces), totalIfcs)

				for _, ifc := range tc.multiDPUInterfaces {
					uifc, err := ifcDAO.GetByID(ctx, nil, ifc.ID, nil)
					assert.Nil(t, err)
					assert.Equal(t, cdbm.InterfaceStatusReady, uifc.Status)
					if uifc.Device != nil {
						assert.Equal(t, *uifc.Device, *ifc.Device)

						if ifc.DeviceInstance != nil {
							assert.Equal(t, *uifc.DeviceInstance, *ifc.DeviceInstance)
						} else {
							assert.Equal(t, *uifc.DeviceInstance, 0)
						}
					}
					if ifc.VirtualFunctionID != nil {
						assert.Equal(t, *uifc.VirtualFunctionID, *ifc.VirtualFunctionID)
					}
					assert.Equal(t, uifc.IsPhysical, ifc.IsPhysical)
					assert.Equal(t, *uifc.VpcPrefixID, *ifc.VpcPrefixID)
				}
			}

			if tc.deviceLessFNNPhysicalInterface != nil {
				physicalInterface, err := ifcDAO.GetByID(ctx, nil, tc.deviceLessFNNPhysicalInterface.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.InterfaceStatusReady, physicalInterface.Status)
				require.NotNil(t, physicalInterface.MacAddress)
				assert.Equal(t, deviceLessFNNPhysicalMacAddress, *physicalInterface.MacAddress)
				assert.Equal(t, []string{"192.0.2.31"}, physicalInterface.IPAddresses)

				virtualInterface, err := ifcDAO.GetByID(ctx, nil, tc.deviceLessFNNVirtualInterface.ID, nil)
				require.NoError(t, err)
				assert.Equal(t, cdbm.InterfaceStatusReady, virtualInterface.Status)
				require.NotNil(t, virtualInterface.MacAddress)
				assert.Equal(t, deviceLessFNNVirtualMacAddress, *virtualInterface.MacAddress)
				assert.Equal(t, []string{"192.0.2.32"}, virtualInterface.IPAddresses)
				require.NotNil(t, virtualInterface.VirtualFunctionID)
				assert.Equal(t, deviceLessFNNVirtualFunctionID, *virtualInterface.VirtualFunctionID)
			}

			for _, instPropStatus := range tc.instanceInventory.NetworkSecurityGroupPropagations {
				updatedInstance, _ := instanceDAO.GetByID(ctx, nil, uuid.MustParse(instPropStatus.Id), nil, false)

				// Prop details should not be nil
				assert.NotNil(t, updatedInstance.NetworkSecurityGroupPropagationDetails)

				// The details should match
				assert.Equal(
					t,
					updatedInstance.NetworkSecurityGroupPropagationDetails.NetworkSecurityGroupPropagationObjectStatus,
					instPropStatus,
					"\n%+v \n != \n %+v\n",
					updatedInstance.NetworkSecurityGroupPropagationDetails.NetworkSecurityGroupPropagationObjectStatus,
					instPropStatus,
				)
			}

			if tc.deletingInstance != nil {
				// Check that Instance 5, which was in Terminating state, DID get its state changed to Ready if Site inventory reports it as Ready
				ui, serr := instanceDAO.GetByID(ctx, nil, tc.deletingInstance.ID, nil, false)
				assert.NoError(t, serr)
				assert.Equal(t, cdbm.InstanceStatusReady, ui.Status)
			}

			for _, instance := range tc.readyInstances {
				ui, serr := instanceDAO.GetByID(ctx, nil, instance.ID, nil, false)
				assert.NoError(t, serr)
				assert.Equal(t, cdbm.InstanceStatusReady, ui.Status)
			}

			for _, instance := range tc.deletedInstances {
				// Check that Instance was deleted as it was in Terminating state and missing from Inventory
				_, err = instanceDAO.GetByID(ctx, nil, instance.ID, nil, false)
				require.Equal(t, cdb.ErrDoesNotExist, err, fmt.Sprintf("Instance %s was not deleted", instance.Name))
				// Check Instance Subnets were deleted for Instance 2
				_, ifcCnt, err := ifcDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{instance.ID}}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, 0, ifcCnt)

				// Check that the machine isAssigned is set to false for Machine 2
				uMachine, err := mDAO.GetByID(ctx, nil, *instance.MachineID, nil, false)
				assert.Nil(t, err)
				assert.Equal(t, false, uMachine.IsAssigned)

				// Check that SSH Key Group Instance associations were deleted
				_, skgiaCnt, err := skgiaDAO.GetAll(ctx, nil, cdbm.SSHKeyGroupInstanceAssociationFilterInput{
					InstanceIDs: []uuid.UUID{instance.ID},
				}, cdbp.PageInput{}, nil)
				assert.Nil(t, err)
				assert.Equal(t, 0, skgiaCnt)
			}

			for _, instance := range tc.missingInstances {
				// Check that Instance has missing flag set
				ui, serr := instanceDAO.GetByID(ctx, nil, instance.ID, nil, false)
				assert.Nil(t, serr)

				if ui.ControllerInstanceID != nil {
					assert.True(t, ui.IsMissingOnSite)
					assert.Equal(t, cdbm.InstanceStatusError, ui.Status)

					sds, _, err := sdDAO.GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{instance.ID.String()}}, cdbp.PageInput{})
					assert.Nil(t, err)
					assert.Equal(t, 1, len(sds), instance.Name)
				} else {
					assert.False(t, ui.IsMissingOnSite)
				}
			}

			if tc.restoredInstance != nil {
				// Check that Instance status is set to Ready
				ui, err := instanceDAO.GetByID(ctx, nil, tc.restoredInstance.ID, nil, false)
				assert.Nil(t, err)
				assert.False(t, ui.IsMissingOnSite)
				assert.Equal(t, cdbm.InstanceStatusReady, ui.Status)
			}

			for _, instance := range tc.unpairedInstances {
				// Check that Instance has controller ID set
				ui, serr := instanceDAO.GetByID(ctx, nil, instance.ID, nil, false)
				assert.Nil(t, serr)
				assert.NotNil(t, ui.ControllerInstanceID)
			}

			for _, instance := range tc.bootCompletedInstances {
				// Check that Instance power status is set to BootCompleted
				ui, serr := instanceDAO.GetByID(ctx, nil, instance.ID, nil, false)
				assert.Nil(t, serr)
				assert.Equal(t, cdbm.InstancePowerStatusBootCompleted, *ui.PowerStatus)
			}

			for _, instance := range tc.notMissingInstances {
				// The page carried no ID list, so absence from it is not evidence the Site
				// dropped the Instance and its state has to survive untouched.
				ui, serr := instanceDAO.GetByID(ctx, nil, instance.ID, nil, false)
				assert.Nil(t, serr)
				assert.False(t, ui.IsMissingOnSite)
				assert.NotEqual(t, cdbm.InstanceStatusError, ui.Status)
			}

			for _, instance := range tc.unchangedInstances {
				// Check that no new status detail has been created for Instance
				sds, _, err := sdDAO.GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{instance.ID.String()}}, cdbp.PageInput{})
				assert.Nil(t, err)
				assert.Equal(t, 1, len(sds))
			}

			if tc.requiredMetadataUpdate {
				assert.True(t, len(tc.clientPoolClient.Calls) > 0)
				assert.Equal(t, len(tc.clientPoolClient.Calls[0].Arguments), 4)

				scReq := tc.clientPoolClient.Calls[0].Arguments[3].(*corev1.InstanceConfigUpdateRequest)
				assert.Equal(t, tc.metadataInstanceUpdate.ControllerInstanceID.String(), scReq.InstanceId.Value)
			}

			if tc.tpmCertificateUpdatedInstance != nil {
				// Verify that the TPM EK certificate was updated from nil to the base64 encoded value
				updatedInstance, err := instanceDAO.GetByID(ctx, nil, tc.tpmCertificateUpdatedInstance.ID, nil, false)
				assert.Nil(t, err)
				assert.NotNil(t, updatedInstance.TpmEkCertificate)
				assert.Equal(t, tpmEKCertBase64, *updatedInstance.TpmEkCertificate)
			}

			// Make sure the deleting interfaces are deleted
			for _, ifc := range tc.deletingInterfaces {
				_, err := ifcDAO.GetByID(ctx, nil, ifc.ID, nil)
				assert.NotNil(t, err)
				assert.Equal(t, cdb.ErrDoesNotExist, err)
			}

			for _, ifc := range tc.readyInterfaces {
				inteface, err := ifcDAO.GetByID(ctx, nil, ifc.ID, nil)
				assert.Nil(t, err)
				assert.Equal(t, cdbm.InterfaceStatusReady, inteface.Status)
			}

			for _, ifc := range tc.clearedRequestedIpInterfaces {
				inteface, err := ifcDAO.GetByID(ctx, nil, ifc.ID, nil)
				assert.Nil(t, err)
				assert.Nil(t, inteface.RequestedIpAddress)
			}

			for _, ifc := range tc.clearedInlineRoutingProfileInterfaces {
				inteface, err := ifcDAO.GetByID(ctx, nil, ifc.ID, nil)
				assert.Nil(t, err)
				assert.Nil(t, inteface.InlineRoutingProfile)
			}

			if tc.deletedInfiniBandInterfaces != nil {
				for _, ibfc := range tc.deletedInfiniBandInterfaces {
					_, err := ibifcDAO.GetByID(ctx, nil, ibfc.ID, nil)
					assert.Equal(t, cdb.ErrDoesNotExist, err)
				}
			}

			if tc.readyInfiniBandInterfaces != nil {
				for _, ibfc := range tc.readyInfiniBandInterfaces {
					ibIfc, err := ibifcDAO.GetByID(ctx, nil, ibfc.ID, nil)
					assert.Nil(t, err)
					assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, ibIfc.Status)
				}
			}

			// Reload to prove active selections update and terminating selections survive config omission.
			// Recent deployment writes must also survive stale termination reports.
			if tc.serviceVpcDeployment != nil {
				persisted, readErr := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession).GetByID(ctx, nil, tc.serviceVpcDeployment.ID, nil)
				require.NoError(t, readErr)
				assert.Equal(t, tc.serviceVpcDeploymentStatus, persisted.Status)
				assert.Equal(t, cdbm.DpuExtensionServiceVpcIDs{serviceVpc.ID.String()}, persisted.ServiceVpcIDs)
			}

			// Verify DPU Extension Service Deployment updates
			if tc.updatedDpuExtServiceDeployments != nil {
				desdDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession)
				for _, desd := range tc.updatedDpuExtServiceDeployments {
					updatedDesd, err := desdDAO.GetByID(ctx, nil, desd.ID, nil)
					assert.Nil(t, err)
					assert.Equal(t, cdbm.DpuExtensionServiceDeploymentStatusRunning, updatedDesd.Status)
					assert.Equal(t, cdbm.DpuExtensionServiceVpcIDs{vpc.ID.String()}, updatedDesd.ServiceVpcIDs)
				}
			}

			// Verify DPU Extension Service Deployment deletions
			if tc.deletedDpuExtServiceDeployments != nil {
				desdDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession)
				for _, desd := range tc.deletedDpuExtServiceDeployments {
					_, err := desdDAO.GetByID(ctx, nil, desd.ID, nil)
					assert.Equal(t, cdb.ErrDoesNotExist, err, fmt.Sprintf("DPU Extension Service Deployment %s should have been deleted", desd.ID.String()))
				}
			}

			for _, expected := range tc.recoveredDpuExtServiceDeployments {
				desdDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession)
				deployments, count, err := desdDAO.GetAll(ctx, nil, cdbm.DpuExtensionServiceDeploymentFilterInput{
					InstanceIDs:            []uuid.UUID{expected.instanceID},
					DpuExtensionServiceIDs: []uuid.UUID{expected.serviceID},
					Versions:               []string{expected.version},
				}, cdbp.PageInput{}, nil)
				require.NoError(t, err)
				require.Equal(t, 1, count)
				require.Len(t, deployments, 1)
				assert.Equal(t, expected.status, deployments[0].Status)
				assert.Equal(t, expected.serviceVpcIDs, deployments[0].ServiceVpcIDs)
			}

			for instanceID, check := range tc.reconciledInterfaces {
				interfaces, _, err := ifcDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{instanceID}}, cdbp.PageInput{}, nil)
				require.NoError(t, err)
				check(t, interfaces)
			}

			if tc.readyNVLinkInterfaces != nil {
				for _, nvIfc := range tc.readyNVLinkInterfaces {
					unvIfc, err := nvifcDAO.GetByID(ctx, nil, nvIfc.ID, nil)
					assert.Nil(t, err)
					assert.Equal(t, cdbm.NVLinkInterfaceStatusReady, unvIfc.Status)
					assert.Equal(t, nvIfc.DeviceInstance, unvIfc.DeviceInstance)
				}
			}

			if tc.deletedNVLinkInterfaces != nil {
				for _, nvIfc := range tc.deletedNVLinkInterfaces {
					_, err := nvifcDAO.GetByID(ctx, nil, nvIfc.ID, nil)
					assert.Equal(t, cdb.ErrDoesNotExist, err)
				}
			}

			if tc.deletingNVLinkInterfaces != nil {
				for _, nvIfc := range tc.deletingNVLinkInterfaces {
					unvIfc, err := nvifcDAO.GetByID(ctx, nil, nvIfc.ID, nil)
					require.NoError(t, err, "NVLink interface %s for instance %s should still exist", nvIfc.ID, nvIfc.InstanceID)
					assert.Equal(t, cdbm.NVLinkInterfaceStatusDeleting, unvIfc.Status)
				}
			}

			for _, expected := range tc.recoveredNVLinkInterfaces {
				nvIfcs, _, err := nvifcDAO.GetAll(ctx, nil, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{expected.instanceID}}, cdbp.PageInput{}, nil)
				require.NoError(t, err)
				matching := slices.DeleteFunc(nvIfcs, func(nvIfc cdbm.NVLinkInterface) bool { return nvIfc.DeviceInstance != expected.deviceInstance })
				require.Len(t, matching, 1, "Instance %s should have one NVLink Interface for GPU %d", expected.instanceID, expected.deviceInstance)
				assert.Equal(t, expected.status, matching[0].Status)
				assert.Equal(t, expected.gpuGUID, matching[0].GpuGUID)
			}
		})
	}

	t.Run("NVLink readiness follows loss and recovery of one GPU", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		ctx := t.Context()
		partition := util.TestBuildNVLinkLogicalPartition(t, fx.dbSession, "nvlink-partition", nil, fx.site, fx.tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)
		partitionID := &corev1.NVLinkLogicalPartitionId{Value: partition.ID.String()}
		domainID := uuid.New()
		var configs []*corev1.InstanceNVLinkGpuConfig
		var synced []*corev1.InstanceNVLinkGpuStatus
		var bindings []*cdbm.NVLinkInterface
		for gpu := range 4 {
			guid := fmt.Sprintf("gpu-%d", gpu)
			bindings = append(bindings, util.TestBuildNVLinkInterface(t, fx.dbSession, fx.instance.ID, fx.site.ID, partition.ID, nil, gpu, &guid, &domainID, cdbm.NVLinkInterfaceStatusReady))
			configs = append(configs, &corev1.InstanceNVLinkGpuConfig{DeviceInstance: uint32(gpu), LogicalPartitionId: partitionID})
			synced = append(synced, &corev1.InstanceNVLinkGpuStatus{
				LogicalPartitionId: partitionID,
				GpuGuid:            &guid,
				DomainId:           &corev1.NVLinkDomainId{Value: domainID.String()},
			})
		}
		// Keep Core's positional alignment: a missing GPU has a status entry but no partition.
		missing := slices.Clone(synced)
		missing[1] = &corev1.InstanceNVLinkGpuStatus{}
		wrongPartition := slices.Clone(synced)
		wrongPartition[1] = &corev1.InstanceNVLinkGpuStatus{
			LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: uuid.NewString()},
		}
		tests := []struct {
			name       string
			status     *corev1.InstanceNVLinkStatus
			wantStatus string
		}{
			{"absent status does not demote", nil, cdbm.NVLinkInterfaceStatusReady},
			{"truncated status does not demote", &corev1.InstanceNVLinkStatus{GpuStatuses: missing[:3], ConfigsSynced: corev1.SyncState_PENDING}, cdbm.NVLinkInterfaceStatusReady},
			{"missing GPU marks only its binding Error", &corev1.InstanceNVLinkStatus{GpuStatuses: missing, ConfigsSynced: corev1.SyncState_PENDING}, cdbm.NVLinkInterfaceStatusError},
			{"matching partition while Pending preserves the error", &corev1.InstanceNVLinkStatus{GpuStatuses: synced, ConfigsSynced: corev1.SyncState_PENDING}, cdbm.NVLinkInterfaceStatusError},
			{"synced inventory restores the same binding", &corev1.InstanceNVLinkStatus{GpuStatuses: synced, ConfigsSynced: corev1.SyncState_SYNCED}, cdbm.NVLinkInterfaceStatusReady},
			{"wrong partition marks only its binding Error", &corev1.InstanceNVLinkStatus{GpuStatuses: wrongPartition, ConfigsSynced: corev1.SyncState_PENDING}, cdbm.NVLinkInterfaceStatusError},
			{"next synced inventory restores the same binding", &corev1.InstanceNVLinkStatus{GpuStatuses: synced, ConfigsSynced: corev1.SyncState_SYNCED}, cdbm.NVLinkInterfaceStatusReady},
		}
		for _, tt := range tests {
			t.Run(tt.name, func(t *testing.T) {
				// Simulate the next inventory interval after the preceding status write.
				past := time.Now().Add(-2 * time.Duration(cutil.DefaultInventoryReceiptInterval))
				_, err := fx.dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", past, fx.instance.ID)
				require.NoError(t, err)

				tenantState := corev1.TenantState_CONFIGURING
				wantInstanceStatus := cdbm.InstanceStatusConfiguring
				if tt.status != nil && tt.status.ConfigsSynced == corev1.SyncState_SYNCED {
					tenantState = corev1.TenantState_READY
					wantInstanceStatus = cdbm.InstanceStatusReady
				}
				controllerID := fx.instance.ControllerInstanceID.String()
				_, err = fx.manager.UpdateInstancesInDB(t.Context(), fx.site.ID, &corev1.InstanceInventory{
					InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
					Timestamp:       timestamppb.Now(),
					Instances: []*corev1.Instance{{
						Id:     &corev1.InstanceId{Value: controllerID},
						Config: &corev1.InstanceConfig{Nvlink: &corev1.InstanceNVLinkConfig{GpuConfigs: configs}},
						Status: &corev1.InstanceStatus{Nvlink: tt.status, Tenant: &corev1.InstanceTenantStatus{State: tenantState}},
					}},
					InventoryPage: &corev1.InventoryPage{
						TotalPages: 1, CurrentPage: 1, PageSize: 1, TotalItems: 1,
						ItemIds: []string{controllerID},
					},
				})
				require.NoError(t, err)

				instance, err := cdbm.NewInstanceDAO(fx.dbSession).GetByID(ctx, nil, fx.instance.ID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, wantInstanceStatus, instance.Status)
				dao := cdbm.NewNVLinkInterfaceDAO(fx.dbSession)
				filter := cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{fx.instance.ID}}
				rows, _, err := dao.GetAll(ctx, nil, filter, cdbp.PageInput{}, nil)
				require.NoError(t, err)
				require.Len(t, rows, len(bindings))
				for _, row := range rows {
					require.True(t, row.DeviceInstance >= 0 && row.DeviceInstance < len(bindings))
					before := bindings[row.DeviceInstance]
					assert.Equal(t, before.ID, row.ID)
					assert.Equal(t, before.GpuGUID, row.GpuGUID)
					assert.Equal(t, before.NVLinkDomainID, row.NVLinkDomainID)
					want := cdbm.NVLinkInterfaceStatusReady
					if row.DeviceInstance == 1 {
						want = tt.wantStatus
					}
					assert.Equal(t, want, row.Status, "GPU %d", row.DeviceInstance)
				}
			})
		}
	})
}

// TestManageInstance_createOrUpdateDpuExtensionServiceDeploymentFromSite checks recovery restores selections so later PATCH requests retain service connectivity.
func TestManageInstance_createOrUpdateDpuExtensionServiceDeploymentFromSite(t *testing.T) {
	const version = "1.0.0"

	tests := []struct {
		name                  string
		activeVersions        []string
		serviceOnAnotherSite  bool
		serviceForOtherTenant bool
		deleted               bool
		staleDelete           bool
		wantDeployment        bool
		wantActive            bool
		wantIdempotent        bool
	}{
		{
			name:           "creates missing deployment idempotently",
			activeVersions: []string{version},
			wantDeployment: true,
			wantActive:     true,
			wantIdempotent: true,
		},
		{
			name:           "restores stale soft-deleted deployment",
			activeVersions: []string{version},
			deleted:        true,
			staleDelete:    true,
			wantDeployment: true,
			wantActive:     true,
		},
		{
			name:           "defers recently soft-deleted deployment",
			activeVersions: []string{version},
			deleted:        true,
		},
		{
			name:                 "skips service on another Site",
			activeVersions:       []string{version},
			serviceOnAnotherSite: true,
		},
		{
			name:                  "skips service owned by another Tenant",
			activeVersions:        []string{version},
			serviceForOtherTenant: true,
		},
		{
			name:           "skips inactive version",
			activeVersions: []string{"2.0.0"},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			dbSession := util.TestInitDB(t)
			t.Cleanup(func() {
				dbSession.Close()
			})
			util.TestSetupSchema(t, dbSession)

			user := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"test-org"}, []string{"admin"})
			ip := util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", "test-org", user)
			site := util.TestBuildSite(t, dbSession, ip, "test-site", cdbm.SiteStatusRegistered, nil, user)
			tenant := util.TestBuildTenant(t, dbSession, "test-tenant", "test-tenant-org", nil, user)
			vpc := util.TestBuildVpc(t, dbSession, ip, site, tenant, "test-vpc")

			instance := &cdbm.Instance{
				ID:                       uuid.New(),
				Name:                     "test-instance",
				TenantID:                 tenant.ID,
				InfrastructureProviderID: ip.ID,
				SiteID:                   site.ID,
				VpcID:                    vpc.ID,
				Labels:                   map[string]string{},
				Status:                   cdbm.InstanceStatusReady,
				CreatedBy:                user.ID,
			}
			_, err := dbSession.DB.NewInsert().Model(instance).Exec(ctx)
			require.NoError(t, err)

			serviceSite := site
			if tc.serviceOnAnotherSite {
				serviceSite = util.TestBuildSite(t, dbSession, ip, "other-site", cdbm.SiteStatusRegistered, nil, user)
			}
			serviceTenant := tenant
			if tc.serviceForOtherTenant {
				serviceTenant = util.TestBuildTenant(t, dbSession, "other-tenant", "other-tenant-org", nil, user)
			}
			service := util.TestBuildDpuExtensionService(
				t,
				dbSession,
				"test-service",
				serviceSite,
				serviceTenant,
				cdbm.DpuExtensionServiceServiceTypeKubernetesPod,
				cutil.GetPtr(version),
				nil,
				tc.activeVersions,
				cdbm.DpuExtensionServiceStatusReady,
				user,
			)

			var existing *cdbm.DpuExtensionServiceDeployment
			deploymentDAO := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession)
			if tc.deleted {
				existing = util.TestBuildDpuExtensionServiceDeployment(
					t,
					dbSession,
					service.ID,
					site.ID,
					tenant.ID,
					instance.ID,
					version,
					cdbm.DpuExtensionServiceDeploymentStatusPending,
					user,
				)
				require.NoError(t, deploymentDAO.Delete(ctx, nil, existing.ID))
				if tc.staleDelete {
					util.TestInventoryAgeDeletedTimestamp(
						ctx,
						t,
						dbSession,
						(*cdbm.DpuExtensionServiceDeployment)(nil),
						existing.ID,
					)
				}
			}

			activity := ManageInstance{dbSession: dbSession}
			reported := &corev1.InstanceDpuExtensionServiceStatus{
				ServiceId:        service.ID.String(),
				Version:          version,
				DeploymentStatus: corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_RUNNING,
			}
			deployment, err := activity.createOrUpdateDpuExtensionServiceDeploymentFromSite(
				ctx,
				nil,
				site,
				instance,
				reported,
				cdbm.DpuExtensionServiceDeploymentStatusRunning,
				cdbm.DpuExtensionServiceVpcIDs{vpc.ID.String()},
			)
			require.NoError(t, err)

			if tc.wantDeployment {
				require.NotNil(t, deployment)
				assert.Equal(t, cdbm.DpuExtensionServiceDeploymentStatusRunning, deployment.Status)
				assert.Equal(t, user.ID, deployment.CreatedBy)
				if existing != nil {
					assert.Equal(t, existing.ID, deployment.ID)
				}
				if tc.wantIdempotent {
					repeated, repeatErr := activity.createOrUpdateDpuExtensionServiceDeploymentFromSite(
						ctx,
						nil,
						site,
						instance,
						reported,
						cdbm.DpuExtensionServiceDeploymentStatusRunning,
						cdbm.DpuExtensionServiceVpcIDs{vpc.ID.String()},
					)
					require.NoError(t, repeatErr)
					require.NotNil(t, repeated)
					assert.Equal(t, deployment.ID, repeated.ID)
				}
			} else {
				assert.Nil(t, deployment)
			}

			deployments, count, err := deploymentDAO.GetAll(
				ctx,
				nil,
				cdbm.DpuExtensionServiceDeploymentFilterInput{
					InstanceIDs:            []uuid.UUID{instance.ID},
					DpuExtensionServiceIDs: []uuid.UUID{service.ID},
					Versions:               []string{version},
					IncludeDeleted:         true,
				},
				cdbp.PageInput{},
				nil,
			)
			require.NoError(t, err)

			if tc.deleted || tc.wantDeployment {
				require.Equal(t, 1, count)
				require.Len(t, deployments, 1)
				if tc.wantActive {
					assert.Equal(t, cdbm.DpuExtensionServiceVpcIDs{vpc.ID.String()}, deployments[0].ServiceVpcIDs)
					assert.Nil(t, deployments[0].Deleted)
				} else {
					assert.NotNil(t, deployments[0].Deleted)
				}
			} else {
				assert.Zero(t, count)
				assert.Empty(t, deployments)
			}
		})
	}
}

// infiniBandRecoveryFixture is an Instance with no InfiniBand Interfaces and a Ready
// InfiniBand Partition owned by its Tenant.
type infiniBandRecoveryFixture struct {
	user      *cdbm.User
	ip        *cdbm.InfrastructureProvider
	site      *cdbm.Site
	tenant    *cdbm.Tenant
	partition *cdbm.InfiniBandPartition
	instance  *cdbm.Instance
}

func newInfiniBandRecoveryFixture(t *testing.T, ctx context.Context, dbSession *cdb.Session) *infiniBandRecoveryFixture {
	f := &infiniBandRecoveryFixture{}
	f.user = util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"test-org"}, []string{"admin"})
	f.ip = util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", "test-org", f.user)
	f.site = util.TestBuildSite(t, dbSession, f.ip, "test-site", cdbm.SiteStatusRegistered, nil, f.user)
	f.tenant = util.TestBuildTenant(t, dbSession, "test-tenant", "test-tenant-org", nil, f.user)
	vpc := util.TestBuildVpc(t, dbSession, f.ip, f.site, f.tenant, "test-vpc")
	f.partition = util.TestBuildInfiniBandPartition(t, dbSession, "test-ibp", f.site, f.tenant, cutil.GetPtr(uuid.New()), cdbm.InfiniBandPartitionStatusReady, false)

	f.instance = &cdbm.Instance{
		ID:                       uuid.New(),
		Name:                     "test-instance",
		TenantID:                 f.tenant.ID,
		InfrastructureProviderID: f.ip.ID,
		SiteID:                   f.site.ID,
		VpcID:                    vpc.ID,
		Labels:                   map[string]string{},
		Status:                   cdbm.InstanceStatusReady,
		CreatedBy:                f.user.ID,
	}
	f.instance.ControllerInstanceID = &f.instance.ID
	_, err := dbSession.DB.NewInsert().Model(f.instance).Exec(ctx)
	require.NoError(t, err)
	return f
}

func TestManageInstance_createOrUpdateInfiniBandInterfaceFromSite(t *testing.T) {
	const device = "MT2910 Family [ConnectX-7]"
	physicalConfig := func(f *infiniBandRecoveryFixture) *corev1.InstanceIBInterfaceConfig {
		return &corev1.InstanceIBInterfaceConfig{
			Device:         device,
			DeviceInstance: 0,
			FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
			IbPartitionId:  &corev1.IBPartitionId{Value: f.partition.ControllerIBPartitionID.String()},
		}
	}
	virtualConfig := func(f *infiniBandRecoveryFixture) *corev1.InstanceIBInterfaceConfig {
		ifc := physicalConfig(f)
		ifc.FunctionType = corev1.InterfaceFunctionType_VIRTUAL_FUNCTION
		ifc.VirtualFunctionId = cutil.GetPtr(uint32(2))
		return ifc
	}
	createInfiniBandInterface := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture, input cdbm.InfiniBandInterfaceCreateInput) *cdbm.InfiniBandInterface {
		input.InstanceID = f.instance.ID
		input.SiteID = f.site.ID
		input.CreatedBy = f.user.ID
		if input.InfiniBandPartitionID == uuid.Nil {
			input.InfiniBandPartitionID = f.partition.ID
		}
		if input.Device == "" {
			input.Device = device
		}
		if input.Status == "" {
			input.Status = cdbm.InfiniBandInterfaceStatusPending
		}
		ibifc, err := cdbm.NewInfiniBandInterfaceDAO(dbSession).Create(ctx, nil, input)
		require.NoError(t, err)
		return ibifc
	}
	deleteInfiniBandInterface := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
		ibifc := createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{
			IsPhysical:   true,
			PhysicalGUID: cutil.GetPtr("1070fd0300bd43ad"),
			GUID:         cutil.GetPtr("1070fd0300bd43ad"),
			Status:       cdbm.InfiniBandInterfaceStatusDeleting,
		})
		require.NoError(t, cdbm.NewInfiniBandInterfaceDAO(dbSession).Delete(ctx, nil, ibifc.ID))
		return ibifc
	}
	updatePartition := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, partition *cdbm.InfiniBandPartition, column string) {
		_, err := dbSession.DB.NewUpdate().Model(partition).Column(column).WherePK().Exec(ctx)
		require.NoError(t, err)
	}

	tests := []struct {
		name   string
		config func(f *infiniBandRecoveryFixture) *corev1.InstanceIBInterfaceConfig
		// setup returns the existing or soft-deleted InfiniBand Interface the recovery should return, if any.
		setup func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface
		// want checks the recovered InfiniBand Interface; nil means recovery skips.
		want func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface)
	}{
		{
			name: "creates physical InfiniBand Interface by Controller IB Partition ID",
			config: func(f *infiniBandRecoveryFixture) *corev1.InstanceIBInterfaceConfig {
				ifc := physicalConfig(f)
				ifc.Vendor = cutil.GetPtr("Mellanox Technologies")
				ifc.DeviceInstance = 1
				return ifc
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Equal(t, f.partition.ID, ibifc.InfiniBandPartitionID)
				assert.Equal(t, f.site.ID, ibifc.SiteID)
				assert.Equal(t, device, ibifc.Device)
				assert.Equal(t, cutil.GetPtr("Mellanox Technologies"), ibifc.Vendor)
				assert.Equal(t, 1, ibifc.DeviceInstance)
				assert.True(t, ibifc.IsPhysical)
				assert.Nil(t, ibifc.VirtualFunctionID)
			},
		},
		{
			name:   "creates virtual function InfiniBand Interface with its ID",
			config: virtualConfig,
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.False(t, ibifc.IsPhysical)
				assert.Equal(t, cutil.GetPtr(2), ibifc.VirtualFunctionID)
			},
		},
		{
			name:   "returns active InfiniBand Interface for the same partition, device, and function",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				return createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{IsPhysical: true})
			},
			want: func(*testing.T, *infiniBandRecoveryFixture, *cdbm.InfiniBandInterface) {},
		},
		{
			name:   "distinguishes InfiniBand Interfaces by partition, device, device instance, and function type",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				other := util.TestBuildInfiniBandPartition(t, dbSession, "other-ibp", f.site, f.tenant, cutil.GetPtr(uuid.New()), cdbm.InfiniBandPartitionStatusReady, false)
				createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{InfiniBandPartitionID: other.ID, IsPhysical: true})
				createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{Device: "other-device", IsPhysical: true})
				createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{DeviceInstance: 1, IsPhysical: true})
				createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{})
				return nil
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Equal(t, f.partition.ID, ibifc.InfiniBandPartitionID)
				assert.Equal(t, device, ibifc.Device)
				assert.Equal(t, 0, ibifc.DeviceInstance)
				assert.True(t, ibifc.IsPhysical)
			},
		},
		{
			name:   "distinguishes virtual functions by ID",
			config: virtualConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{VirtualFunctionID: cutil.GetPtr(1)})
				return nil
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Equal(t, cutil.GetPtr(2), ibifc.VirtualFunctionID)
			},
		},
		{
			name:   "restores stale soft-deleted InfiniBand Interface as Pending without its old GUIDs",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				ibifc := deleteInfiniBandInterface(t, ctx, dbSession, f)
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.InfiniBandInterface)(nil), ibifc.ID)
				return ibifc
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Nil(t, ibifc.Deleted)
				assert.Nil(t, ibifc.PhysicalGUID)
				assert.Nil(t, ibifc.GUID)
			},
		},
		{
			name:   "defers recently soft-deleted InfiniBand Interface",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				deleteInfiniBandInterface(t, ctx, dbSession, f)
				return nil
			},
		},
		{
			name: "restores soft-deleted REST-created virtual function when the Site reports no ID",
			config: func(f *infiniBandRecoveryFixture) *corev1.InstanceIBInterfaceConfig {
				ifc := virtualConfig(f)
				ifc.VirtualFunctionId = nil
				return ifc
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				ibifc := createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{VirtualFunctionID: cutil.GetPtr(1)})
				require.NoError(t, cdbm.NewInfiniBandInterfaceDAO(dbSession).Delete(ctx, nil, ibifc.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.InfiniBandInterface)(nil), ibifc.ID)
				return ibifc
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Nil(t, ibifc.Deleted)
				assert.Equal(t, cutil.GetPtr(1), ibifc.VirtualFunctionID)
			},
		},
		{
			name: "restores soft-deleted InfiniBand Interface with the reported vendor",
			config: func(f *infiniBandRecoveryFixture) *corev1.InstanceIBInterfaceConfig {
				ifc := physicalConfig(f)
				ifc.Vendor = cutil.GetPtr("Mellanox Technologies")
				return ifc
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				ibifc := createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{IsPhysical: true, Vendor: cutil.GetPtr("Old Vendor")})
				require.NoError(t, cdbm.NewInfiniBandInterfaceDAO(dbSession).Delete(ctx, nil, ibifc.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.InfiniBandInterface)(nil), ibifc.ID)
				return ibifc
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Equal(t, cutil.GetPtr("Mellanox Technologies"), ibifc.Vendor)
			},
		},
		{
			name:   "restores soft-deleted InfiniBand Interface without a vendor the Site no longer reports",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				ibifc := createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{IsPhysical: true, Vendor: cutil.GetPtr("Old Vendor")})
				require.NoError(t, cdbm.NewInfiniBandInterfaceDAO(dbSession).Delete(ctx, nil, ibifc.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.InfiniBandInterface)(nil), ibifc.ID)
				return ibifc
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Nil(t, ibifc.Vendor)
			},
		},
		{
			name:   "skips InfiniBand Interface an Instance update is removing",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{IsPhysical: true, Status: cdbm.InfiniBandInterfaceStatusDeleting})
				return nil
			},
		},
		{
			name:   "creates InfiniBand Interface while an Instance update removes another one",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				createInfiniBandInterface(t, ctx, dbSession, f, cdbm.InfiniBandInterfaceCreateInput{DeviceInstance: 1, IsPhysical: true, Status: cdbm.InfiniBandInterfaceStatusDeleting})
				return nil
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Equal(t, 0, ibifc.DeviceInstance)
			},
		},
		{
			name: "skips unknown Controller IB Partition ID",
			config: func(f *infiniBandRecoveryFixture) *corev1.InstanceIBInterfaceConfig {
				ifc := physicalConfig(f)
				ifc.IbPartitionId = &corev1.IBPartitionId{Value: uuid.NewString()}
				return ifc
			},
		},
		{
			name:   "skips InfiniBand Partition owned by another Tenant",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				f.partition.TenantID = util.TestBuildTenant(t, dbSession, "other-tenant", "other-tenant-org", nil, f.user).ID
				updatePartition(t, ctx, dbSession, f.partition, "tenant_id")
				return nil
			},
		},
		{
			name:   "skips InfiniBand Partition on another Site",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				f.partition.SiteID = util.TestBuildSite(t, dbSession, f.ip, "other-site", cdbm.SiteStatusRegistered, nil, f.user).ID
				updatePartition(t, ctx, dbSession, f.partition, "site_id")
				return nil
			},
		},
		{
			name:   "creates InfiniBand Interface for a Partition that is not Ready yet",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *infiniBandRecoveryFixture) *cdbm.InfiniBandInterface {
				f.partition.Status = cdbm.InfiniBandPartitionStatusPending
				updatePartition(t, ctx, dbSession, f.partition, "status")
				return nil
			},
			want: func(t *testing.T, f *infiniBandRecoveryFixture, ibifc *cdbm.InfiniBandInterface) {
				assert.Equal(t, f.partition.ID, ibifc.InfiniBandPartitionID)
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			dbSession := util.TestInitDB(t)
			t.Cleanup(func() {
				dbSession.Close()
			})
			util.TestSetupSchema(t, dbSession)

			f := newInfiniBandRecoveryFixture(t, ctx, dbSession)
			var existing *cdbm.InfiniBandInterface
			if tc.setup != nil {
				existing = tc.setup(t, ctx, dbSession, f)
			}
			ibifcDAO := cdbm.NewInfiniBandInterfaceDAO(dbSession)
			before, _, err := ibifcDAO.GetAll(ctx, nil, cdbm.InfiniBandInterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)

			activity := ManageInstance{dbSession: dbSession}
			config := tc.config(f)
			ibifc, err := activity.createOrUpdateInfiniBandInterfaceFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)

			after, _, err := ibifcDAO.GetAll(ctx, nil, cdbm.InfiniBandInterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)
			if tc.want == nil {
				assert.Nil(t, ibifc)
				assert.Equal(t, before, after)
				return
			}

			require.NotNil(t, ibifc)
			assert.Equal(t, cdbm.InfiniBandInterfaceStatusPending, ibifc.Status)
			assert.Equal(t, f.user.ID, ibifc.CreatedBy)
			wantLen := len(before) + 1
			if existing != nil {
				assert.Equal(t, existing.ID, ibifc.ID)
				if slices.ContainsFunc(before, func(b cdbm.InfiniBandInterface) bool { return b.ID == existing.ID }) {
					wantLen = len(before)
				}
			}
			tc.want(t, f, ibifc)
			require.Len(t, after, wantLen)

			repeated, err := activity.createOrUpdateInfiniBandInterfaceFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)
			require.NotNil(t, repeated)
			assert.Equal(t, ibifc.ID, repeated.ID)
		})
	}
}

// interfaceRecoveryFixture is an Instance with no Interfaces whose VPC holds a Subnet and a VPC Prefix.
type interfaceRecoveryFixture struct {
	user      *cdbm.User
	ip        *cdbm.InfrastructureProvider
	site      *cdbm.Site
	tenant    *cdbm.Tenant
	vpc       *cdbm.Vpc
	subnet    *cdbm.Subnet
	segmentID uuid.UUID
	vpcPrefix *cdbm.VpcPrefix
	instance  *cdbm.Instance
}

func newInterfaceRecoveryFixture(t *testing.T, ctx context.Context, dbSession *cdb.Session) *interfaceRecoveryFixture {
	f := &interfaceRecoveryFixture{segmentID: uuid.New()}
	f.user = util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"test-org"}, []string{"admin"})
	f.ip = util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", "test-org", f.user)
	f.site = util.TestBuildSite(t, dbSession, f.ip, "test-site", cdbm.SiteStatusRegistered, nil, f.user)
	f.tenant = util.TestBuildTenant(t, dbSession, "test-tenant", "test-tenant-org", nil, f.user)
	f.vpc = util.TestBuildVpc(t, dbSession, f.ip, f.site, f.tenant, "test-vpc")
	f.vpc.ControllerVpcID = cutil.GetPtr(uuid.New())
	f.vpc.Status = cdbm.VpcStatusReady
	_, err := dbSession.DB.NewUpdate().Model(f.vpc).Column("controller_vpc_id", "status").WherePK().Exec(ctx)
	require.NoError(t, err)
	f.subnet = util.TestBuildSubnet(t, dbSession, f.tenant, f.vpc, "test-subnet", cdbm.SubnetStatusReady, &f.segmentID)
	f.vpcPrefix = util.TestBuildVPCPrefix(t, dbSession, "test-vpc-prefix", f.site, f.tenant, f.vpc.ID, nil, cutil.GetPtr("192.0.2.0/28"), cutil.GetPtr(28), cdbm.VpcPrefixStatusReady, f.user)

	f.instance = f.addInstance(t, ctx, dbSession, "test-instance")
	return f
}

// addInstance adds a Ready Instance with no Interfaces to the fixture's VPC.
func (f *interfaceRecoveryFixture) addInstance(t *testing.T, ctx context.Context, dbSession *cdb.Session, name string) *cdbm.Instance {
	instance := &cdbm.Instance{
		ID:                       uuid.New(),
		Name:                     name,
		TenantID:                 f.tenant.ID,
		InfrastructureProviderID: f.ip.ID,
		SiteID:                   f.site.ID,
		VpcID:                    f.vpc.ID,
		Labels:                   map[string]string{},
		Status:                   cdbm.InstanceStatusReady,
		CreatedBy:                f.user.ID,
	}
	instance.ControllerInstanceID = &instance.ID
	_, err := dbSession.DB.NewInsert().Model(instance).Exec(ctx)
	require.NoError(t, err)
	return instance
}

func TestManageInstance_createOrUpdateInterfaceFromSite(t *testing.T) {
	segmentConfig := func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
		return &corev1.InstanceInterfaceConfig{
			FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
			NetworkDetails: &corev1.InstanceInterfaceConfig_SegmentId{SegmentId: &corev1.NetworkSegmentId{Value: f.segmentID.String()}},
		}
	}
	vpcConfig := func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
		return &corev1.InstanceInterfaceConfig{
			FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
			NetworkDetails: &corev1.InstanceInterfaceConfig_Vpc{Vpc: &corev1.InstanceInterfaceVpcSelection{
				VpcId:      &corev1.VpcId{Value: f.vpc.ControllerVpcID.String()},
				FamilyMode: corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_DUAL_STACK,
			}},
		}
	}
	vpcPrefixConfig := func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
		return &corev1.InstanceInterfaceConfig{
			FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
			NetworkDetails: &corev1.InstanceInterfaceConfig_VpcPrefixId{VpcPrefixId: &corev1.VpcPrefixId{Value: f.vpcPrefix.ID.String()}},
		}
	}
	createInterface := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture, input cdbm.InterfaceCreateInput) *cdbm.Interface {
		input.InstanceID = f.instance.ID
		input.CreatedBy = f.user.ID
		if input.Status == "" {
			input.Status = cdbm.InterfaceStatusPending
		}
		ifc, err := cdbm.NewInterfaceDAO(dbSession).Create(ctx, nil, input)
		require.NoError(t, err)
		return ifc
	}
	createSubnetInterface := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture, status string) *cdbm.Interface {
		return createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{SubnetID: &f.subnet.ID, IsPhysical: true, Status: status})
	}
	returnsExisting := func(*testing.T, *interfaceRecoveryFixture, *cdbm.Interface) {}
	observedDevice := cutil.GetPtr("observed-device")
	deleteSubnetInterface := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
		ifc := createSubnetInterface(t, ctx, dbSession, f, cdbm.InterfaceStatusDeleting)
		require.NoError(t, cdbm.NewInterfaceDAO(dbSession).Delete(ctx, nil, ifc.ID))
		return ifc
	}
	otherTenant := func(t *testing.T, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Tenant {
		return util.TestBuildTenant(t, dbSession, "other-tenant", "other-tenant-org", nil, f.user)
	}

	tests := []struct {
		name   string
		config func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig
		// setup returns the existing or soft-deleted Interface the recovery should return, if any.
		setup func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface
		// want checks the recovered Interface; nil means recovery skips.
		want func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface)
	}{
		{
			name:   "creates Subnet Interface by Network Segment ID",
			config: segmentConfig,
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				require.NotNil(t, ifc.SubnetID)
				assert.Equal(t, f.subnet.ID, *ifc.SubnetID)
				assert.True(t, ifc.IsPhysical)
			},
		},
		{
			name: "creates device-bound VPC Prefix virtual function with its requested IP address",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				return &corev1.InstanceInterfaceConfig{
					FunctionType:      corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
					NetworkDetails:    &corev1.InstanceInterfaceConfig_VpcPrefixId{VpcPrefixId: &corev1.VpcPrefixId{Value: f.vpcPrefix.ID.String()}},
					Device:            cutil.GetPtr("BlueField"),
					DeviceInstance:    1,
					VirtualFunctionId: cutil.GetPtr(uint32(2)),
					IpAddress:         cutil.GetPtr("192.0.2.5"),
				}
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				require.NotNil(t, ifc.VpcPrefixID)
				assert.Equal(t, f.vpcPrefix.ID, *ifc.VpcPrefixID)
				assert.Nil(t, ifc.VpcID)
				assert.False(t, ifc.IsPhysical)
				assert.Equal(t, cutil.GetPtr("BlueField"), ifc.Device)
				assert.Equal(t, cutil.GetPtr(1), ifc.DeviceInstance)
				assert.Equal(t, cutil.GetPtr(2), ifc.VirtualFunctionID)
				assert.Equal(t, cutil.GetPtr("192.0.2.5"), ifc.RequestedIpAddress)
			},
		},
		{
			name:   "creates VPC selection by Controller VPC ID with its family mode",
			config: vpcConfig,
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				require.NotNil(t, ifc.VpcID)
				assert.Equal(t, f.vpc.ID, *ifc.VpcID)
				assert.Equal(t, cutil.GetPtr(cdbm.InterfaceVpcIPFamilyModeDualStack), ifc.VpcIPFamilyMode)
			},
		},
		{
			name:   "restores stale soft-deleted Interface as Pending",
			config: segmentConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				ifc := deleteSubnetInterface(t, ctx, dbSession, f)
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Interface)(nil), ifc.ID)
				return ifc
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Nil(t, ifc.Deleted)
			},
		},
		{
			name:   "restores VPC selection with the reported family mode, resetting what it last observed",
			config: vpcConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				ifc := createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{
					VpcID: &f.vpc.ID, VpcIPFamilyMode: cutil.GetPtr(cdbm.InterfaceVpcIPFamilyModeIPv4Only), VpcPrefixID: &f.vpcPrefix.ID,
					IsPhysical: true, Device: observedDevice, DeviceInstance: cutil.GetPtr(1), RequestedIpAddress: cutil.GetPtr("192.0.2.9"),
					InlineRoutingProfile: &cdbm.InterfaceInlineRoutingProfile{}, Status: cdbm.InterfaceStatusDeleting,
				})
				interfaceDAO := cdbm.NewInterfaceDAO(dbSession)
				_, err := interfaceDAO.Update(ctx, nil, cdbm.InterfaceUpdateInput{
					InterfaceID: ifc.ID, SecondaryVpcPrefixID: &f.vpcPrefix.ID, MacAddress: cutil.GetPtr("02:00:00:00:00:09"),
					IpAddresses: []string{"192.0.2.9"}, IPPrefixes: []string{"192.0.2.9/32"},
				})
				require.NoError(t, err)
				require.NoError(t, interfaceDAO.Delete(ctx, nil, ifc.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Interface)(nil), ifc.ID)
				return ifc
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, cutil.GetPtr(cdbm.InterfaceVpcIPFamilyModeDualStack), ifc.VpcIPFamilyMode)
				assert.Nil(t, ifc.VpcPrefixID)
				assert.Nil(t, ifc.SecondaryVpcPrefixID)
				assert.Nil(t, ifc.MacAddress)
				assert.Nil(t, ifc.Device)
				assert.Nil(t, ifc.DeviceInstance)
				assert.Nil(t, ifc.RequestedIpAddress)
				assert.Nil(t, ifc.InlineRoutingProfile)
				assert.Empty(t, ifc.IPAddresses)
				assert.Empty(t, ifc.IPPrefixes)
			},
		},
		{
			name: "restores VPC Prefix Interface with its VPC Prefix and the reported config",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				return &corev1.InstanceInterfaceConfig{
					FunctionType:      corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
					NetworkDetails:    &corev1.InstanceInterfaceConfig_VpcPrefixId{VpcPrefixId: &corev1.VpcPrefixId{Value: f.vpcPrefix.ID.String()}},
					Device:            cutil.GetPtr("BlueField"),
					DeviceInstance:    1,
					VirtualFunctionId: cutil.GetPtr(uint32(2)),
					IpAddress:         cutil.GetPtr("192.0.2.5"),
				}
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				ifc := createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{
					VpcPrefixID: &f.vpcPrefix.ID, Device: cutil.GetPtr("BlueField"), DeviceInstance: cutil.GetPtr(1), VirtualFunctionID: cutil.GetPtr(2),
					RequestedIpAddress: cutil.GetPtr("192.0.2.9"), Status: cdbm.InterfaceStatusDeleting,
				})
				require.NoError(t, cdbm.NewInterfaceDAO(dbSession).Delete(ctx, nil, ifc.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Interface)(nil), ifc.ID)
				return ifc
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, &f.vpcPrefix.ID, ifc.VpcPrefixID)
				assert.Equal(t, cutil.GetPtr("BlueField"), ifc.Device)
				assert.Equal(t, cutil.GetPtr(1), ifc.DeviceInstance)
				assert.Equal(t, cutil.GetPtr(2), ifc.VirtualFunctionID)
				assert.Equal(t, cutil.GetPtr("192.0.2.5"), ifc.RequestedIpAddress)
			},
		},
		{
			name:   "restores a deleted virtual VPC selection as the physical function the Site reports",
			config: vpcConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				ifc := createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{
					VpcID: &f.vpc.ID, VirtualFunctionID: cutil.GetPtr(3), Status: cdbm.InterfaceStatusDeleting,
				})
				require.NoError(t, cdbm.NewInterfaceDAO(dbSession).Delete(ctx, nil, ifc.ID))
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Interface)(nil), ifc.ID)
				return ifc
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.True(t, ifc.IsPhysical)
				assert.Nil(t, ifc.VirtualFunctionID)
			},
		},
		{
			name: "restores a deleted physical Subnet Interface as the virtual function the Site reports",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				config := segmentConfig(f)
				config.FunctionType = corev1.InterfaceFunctionType_VIRTUAL_FUNCTION
				return config
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				ifc := deleteSubnetInterface(t, ctx, dbSession, f)
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Interface)(nil), ifc.ID)
				return ifc
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.False(t, ifc.IsPhysical)
				assert.Nil(t, ifc.VirtualFunctionID)
			},
		},
		{
			name:   "defers recently soft-deleted Interface",
			config: segmentConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				deleteSubnetInterface(t, ctx, dbSession, f)
				return nil
			},
		},
		{
			name:   "returns Subnet Interface matched by its Subnet alone",
			config: segmentConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				return createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{SubnetID: &f.subnet.ID, Device: observedDevice})
			},
			want: returnsExisting,
		},
		{
			name:   "returns device-less VPC selection with its resolved VPC Prefix and observed device",
			config: vpcConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				return createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{
					VpcID: &f.vpc.ID, VpcPrefixID: &f.vpcPrefix.ID, Device: observedDevice, DeviceInstance: cutil.GetPtr(0), IsPhysical: true,
				})
			},
			want: returnsExisting,
		},
		{
			name: "returns device-less VPC Prefix Interface with its observed device and virtual function ID",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := vpcPrefixConfig(f)
				ifc.FunctionType = corev1.InterfaceFunctionType_VIRTUAL_FUNCTION
				return ifc
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				return createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{
					VpcPrefixID: &f.vpcPrefix.ID, Device: observedDevice, VirtualFunctionID: cutil.GetPtr(3),
				})
			},
			want: returnsExisting,
		},
		{
			name:   "distinguishes device-less VPC Prefix physical and virtual functions",
			config: vpcPrefixConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{VpcPrefixID: &f.vpcPrefix.ID})
				return nil
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.True(t, ifc.IsPhysical)
			},
		},
		{
			name:   "distinguishes VPC Prefix Interface from VPC selection resolved to that VPC Prefix",
			config: vpcPrefixConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{VpcID: &f.vpc.ID, VpcPrefixID: &f.vpcPrefix.ID, IsPhysical: true})
				return nil
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Nil(t, ifc.VpcID)
			},
		},
		{
			name: "distinguishes device-bound Interfaces by device instance",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := vpcConfig(f)
				ifc.Device = cutil.GetPtr("BlueField")
				ifc.DeviceInstance = 1
				return ifc
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{
					VpcID: &f.vpc.ID, Device: cutil.GetPtr("BlueField"), DeviceInstance: cutil.GetPtr(0), IsPhysical: true,
				})
				return nil
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, cutil.GetPtr(1), ifc.DeviceInstance)
			},
		},
		{
			name: "distinguishes device-bound virtual functions by ID",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := vpcPrefixConfig(f)
				ifc.FunctionType = corev1.InterfaceFunctionType_VIRTUAL_FUNCTION
				ifc.Device = cutil.GetPtr("BlueField")
				ifc.VirtualFunctionId = cutil.GetPtr(uint32(2))
				return ifc
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{
					VpcPrefixID: &f.vpcPrefix.ID, Device: cutil.GetPtr("BlueField"), DeviceInstance: cutil.GetPtr(0), VirtualFunctionID: cutil.GetPtr(1),
				})
				return nil
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, cutil.GetPtr(2), ifc.VirtualFunctionID)
			},
		},
		{
			name:   "skips an Interface an Instance update is removing",
			config: segmentConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createSubnetInterface(t, ctx, dbSession, f, cdbm.InterfaceStatusDeleting)
				return nil
			},
		},
		{
			name:   "returns the active Interface an Instance update is not removing",
			config: segmentConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createSubnetInterface(t, ctx, dbSession, f, cdbm.InterfaceStatusDeleting)
				return createSubnetInterface(t, ctx, dbSession, f, cdbm.InterfaceStatusPending)
			},
			want: returnsExisting,
		},
		{
			name:   "recovers while an Instance update removes a different Interface",
			config: vpcConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createSubnetInterface(t, ctx, dbSession, f, cdbm.InterfaceStatusDeleting)
				return nil
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, &f.vpc.ID, ifc.VpcID)
			},
		},
		{
			name: "skips unknown Network Segment",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := segmentConfig(f)
				ifc.NetworkDetails = &corev1.InstanceInterfaceConfig_SegmentId{SegmentId: &corev1.NetworkSegmentId{Value: uuid.NewString()}}
				return ifc
			},
		},
		{
			name:   "skips Subnet owned by another Tenant",
			config: segmentConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				f.subnet.TenantID = otherTenant(t, dbSession, f).ID
				_, err := dbSession.DB.NewUpdate().Model(f.subnet).Column("tenant_id").WherePK().Exec(ctx)
				require.NoError(t, err)
				return nil
			},
		},
		{
			name:   "skips Subnet outside the Instance's VPC",
			config: segmentConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				f.subnet.VpcID = util.TestBuildVpc(t, dbSession, f.ip, f.site, f.tenant, "other-vpc").ID
				_, err := dbSession.DB.NewUpdate().Model(f.subnet).Column("vpc_id").WherePK().Exec(ctx)
				require.NoError(t, err)
				return nil
			},
		},
		{
			name:   "recovers cross-Tenant VPC Prefix Interface",
			config: vpcPrefixConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				f.vpcPrefix.TenantID = otherTenant(t, dbSession, f).ID
				_, err := dbSession.DB.NewUpdate().Model(f.vpcPrefix).Column("tenant_id").WherePK().Exec(ctx)
				require.NoError(t, err)
				return nil
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, &f.vpcPrefix.ID, ifc.VpcPrefixID)
			},
		},
		{
			name: "sets the virtual function ID Core allocated on the Interface REST stores without one",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := vpcPrefixConfig(f)
				ifc.FunctionType = corev1.InterfaceFunctionType_VIRTUAL_FUNCTION
				ifc.VirtualFunctionId = cutil.GetPtr(uint32(0))
				return ifc
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				return createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{VpcPrefixID: &f.vpcPrefix.ID})
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, cutil.GetPtr(0), ifc.VirtualFunctionID)
			},
		},
		{
			name: "skips when more than one Interface without a virtual function ID could match",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := vpcPrefixConfig(f)
				ifc.FunctionType = corev1.InterfaceFunctionType_VIRTUAL_FUNCTION
				ifc.VirtualFunctionId = cutil.GetPtr(uint32(0))
				return ifc
			},
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{VpcPrefixID: &f.vpcPrefix.ID})
				createInterface(t, ctx, dbSession, f, cdbm.InterfaceCreateInput{VpcPrefixID: &f.vpcPrefix.ID})
				return nil
			},
		},
		{
			name:   "recovers cross-Tenant VPC selection",
			config: vpcConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				f.vpc.TenantID = otherTenant(t, dbSession, f).ID
				_, err := dbSession.DB.NewUpdate().Model(f.vpc).Column("tenant_id").WherePK().Exec(ctx)
				require.NoError(t, err)
				return nil
			},
			want: func(t *testing.T, f *interfaceRecoveryFixture, ifc *cdbm.Interface) {
				assert.Equal(t, &f.vpc.ID, ifc.VpcID)
			},
		},
		{
			name:   "skips Instance with an automatic network",
			config: vpcConfig,
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *interfaceRecoveryFixture) *cdbm.Interface {
				f.instance.AutoNetwork = true
				_, err := dbSession.DB.NewUpdate().Model(f.instance).Column("auto_network").WherePK().Exec(ctx)
				require.NoError(t, err)
				return nil
			},
		},
		{
			name: "skips IPv6 interface configuration",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := segmentConfig(f)
				ifc.Ipv6InterfaceConfig = &corev1.InstanceInterfaceIpv6Config{}
				return ifc
			},
		},
		{
			name: "skips VPC selection without a family mode",
			config: func(f *interfaceRecoveryFixture) *corev1.InstanceInterfaceConfig {
				ifc := vpcConfig(f)
				ifc.GetVpc().FamilyMode = corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_UNSPECIFIED
				return ifc
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			dbSession := util.TestInitDB(t)
			t.Cleanup(func() {
				dbSession.Close()
			})
			util.TestSetupSchema(t, dbSession)

			f := newInterfaceRecoveryFixture(t, ctx, dbSession)
			var existing *cdbm.Interface
			if tc.setup != nil {
				existing = tc.setup(t, ctx, dbSession, f)
			}
			interfaceDAO := cdbm.NewInterfaceDAO(dbSession)
			before, _, err := interfaceDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)

			activity := ManageInstance{dbSession: dbSession}
			config := tc.config(f)
			ifc, err := activity.createOrUpdateInterfaceFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)

			after, _, err := interfaceDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)
			if tc.want == nil {
				assert.Nil(t, ifc)
				assert.Equal(t, before, after)
				return
			}

			require.NotNil(t, ifc)
			assert.Equal(t, cdbm.InterfaceStatusPending, ifc.Status)
			assert.Equal(t, f.user.ID, ifc.CreatedBy)
			wantLen := len(before) + 1
			if existing != nil {
				assert.Equal(t, existing.ID, ifc.ID)
				if slices.ContainsFunc(before, func(b cdbm.Interface) bool { return b.ID == existing.ID }) {
					wantLen = len(before)
				}
			}
			tc.want(t, f, ifc)
			require.Len(t, after, wantLen)

			repeated, err := activity.createOrUpdateInterfaceFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)
			require.NotNil(t, repeated)
			assert.Equal(t, ifc.ID, repeated.ID)
		})
	}
}

func TestManageInstance_createOrUpdateSpectrumXAttachmentFromSite(t *testing.T) {
	const device = "ConnectX-8"
	physicalConfig := func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment {
		return &corev1.InstanceSpxAttachment{
			Device:         device,
			DeviceInstance: 0,
			SpxPartitionId: &corev1.SpxPartitionId{Value: f.partition.ID.String()},
			AttachmentType: corev1.SpxAttachmentType_Physical,
		}
	}
	virtualConfig := func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment {
		sxa := physicalConfig(f)
		sxa.AttachmentType = corev1.SpxAttachmentType_Virtual
		sxa.AttachmentVf = &corev1.SpxAttachmentVf{VfIndex: 2}
		return sxa
	}
	createAttachment := func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture, input cdbm.SpectrumXAttachmentCreateInput) *cdbm.SpectrumXAttachment {
		input.InstanceID = f.instance.ID
		input.SiteID = f.site.ID
		input.CreatedBy = f.user.ID
		if input.SpectrumXPartitionID == uuid.Nil {
			input.SpectrumXPartitionID = f.partition.ID
		}
		if input.Device == "" {
			input.Device = device
		}
		if input.AttachmentType == "" {
			input.AttachmentType = cdbm.SpectrumXAttachmentTypePhysical
		}
		if input.Status == "" {
			input.Status = cdbm.SpectrumXAttachmentStatusPending
		}
		sxa, err := cdbm.NewSpectrumXAttachmentDAO(f.dbSession).Create(ctx, nil, input)
		require.NoError(t, err)
		return sxa
	}
	deleteAttachment := func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture, input cdbm.SpectrumXAttachmentCreateInput) *cdbm.SpectrumXAttachment {
		input.MacAddress = cutil.GetPtr("02:00:00:00:00:01")
		input.IPAddress = cutil.GetPtr("192.0.2.10")
		input.Status = cdbm.SpectrumXAttachmentStatusDeleting
		sxa := createAttachment(t, ctx, f, input)
		require.NoError(t, cdbm.NewSpectrumXAttachmentDAO(f.dbSession).Delete(ctx, nil, sxa.ID))
		return sxa
	}
	// staleDeletedAttachment soft-deletes an attachment past the inventory staleness window.
	staleDeletedAttachment := func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture, input cdbm.SpectrumXAttachmentCreateInput) *cdbm.SpectrumXAttachment {
		sxa := deleteAttachment(t, ctx, f, input)
		util.TestInventoryAgeDeletedTimestamp(ctx, t, f.dbSession, (*cdbm.SpectrumXAttachment)(nil), sxa.ID)
		return sxa
	}
	updatePartition := func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture, column string) {
		_, err := f.dbSession.DB.NewUpdate().Model(f.partition).Column(column).WherePK().Exec(ctx)
		require.NoError(t, err)
	}

	tests := []struct {
		name   string
		config func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment
		// setup returns the existing or soft-deleted SpectrumX Attachment the recovery should return, if any.
		setup func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment
		// want checks the recovered SpectrumX Attachment; nil means recovery skips.
		want func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment)
	}{
		{
			name: "creates Physical SpectrumX Attachment for the reported partition and device",
			config: func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment {
				sxa := physicalConfig(f)
				sxa.DeviceInstance = 1
				return sxa
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, f.partition.ID, sxa.SpectrumXPartitionID)
				assert.Equal(t, f.site.ID, sxa.SiteID)
				assert.Equal(t, device, sxa.Device)
				assert.Equal(t, 1, sxa.DeviceInstance)
				assert.Equal(t, cdbm.SpectrumXAttachmentTypePhysical, sxa.AttachmentType)
				assert.Nil(t, sxa.VirtualFunctionID)
			},
		},
		{
			name:   "creates Virtual SpectrumX Attachment with its virtual function ID",
			config: virtualConfig,
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, cdbm.SpectrumXAttachmentTypeVirtual, sxa.AttachmentType)
				assert.Equal(t, cutil.GetPtr(2), sxa.VirtualFunctionID)
			},
		},
		{
			name: "creates OVS SpectrumX Attachment with its bridge and OVN network names",
			config: func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment {
				sxa := physicalConfig(f)
				sxa.AttachmentType = corev1.SpxAttachmentType_OVS
				sxa.AttachmentOvs = &corev1.SpxAttachmentOvs{BridgeName: "br-int", OvnNetworkName: cutil.GetPtr("tenant-net")}
				return sxa
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, cdbm.SpectrumXAttachmentTypeOVS, sxa.AttachmentType)
				assert.Equal(t, cutil.GetPtr("br-int"), sxa.BridgeName)
				assert.Equal(t, cutil.GetPtr("tenant-net"), sxa.OvnNetworkName)
			},
		},
		{
			name:   "returns active SpectrumX Attachment with the same identity regardless of virtual function ID",
			config: virtualConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				return createAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{
					AttachmentType:    cdbm.SpectrumXAttachmentTypeVirtual,
					VirtualFunctionID: cutil.GetPtr(1),
				})
			},
			want: func(*testing.T, *spectrumXInventoryFixture, *cdbm.SpectrumXAttachment) {},
		},
		{
			name:   "distinguishes SpectrumX Attachments by partition, device, device instance, and attachment type",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				other := util.TestBuildSpectrumXPartition(t, f.dbSession, "other-sxp", f.site, f.tenant, nil, cdbm.SpectrumXPartitionStatusReady, false)
				createAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{SpectrumXPartitionID: other.ID})
				createAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{Device: "other-device"})
				createAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{DeviceInstance: 1})
				createAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{AttachmentType: cdbm.SpectrumXAttachmentTypeVirtual, VirtualFunctionID: cutil.GetPtr(1)})
				return nil
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, f.partition.ID, sxa.SpectrumXPartitionID)
				assert.Equal(t, device, sxa.Device)
				assert.Equal(t, 0, sxa.DeviceInstance)
				assert.Equal(t, cdbm.SpectrumXAttachmentTypePhysical, sxa.AttachmentType)
			},
		},
		{
			name:   "restores stale soft-deleted SpectrumX Attachment as Pending without its old addresses",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				return staleDeletedAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{})
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Nil(t, sxa.Deleted)
				assert.Nil(t, sxa.MacAddress)
				assert.Nil(t, sxa.IPAddress)
			},
		},
		// The virtual function ID and OVS metadata are not part of the identity, so restoring an
		// older row must take them from the reported config rather than keep the old values.
		{
			name:   "restores soft-deleted Virtual SpectrumX Attachment with the reported virtual function ID",
			config: virtualConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				return staleDeletedAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{
					AttachmentType:    cdbm.SpectrumXAttachmentTypeVirtual,
					VirtualFunctionID: cutil.GetPtr(1),
				})
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, cutil.GetPtr(2), sxa.VirtualFunctionID)
			},
		},
		{
			name: "restores soft-deleted OVS SpectrumX Attachment with the reported bridge and without a removed OVN network name",
			config: func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment {
				sxa := physicalConfig(f)
				sxa.AttachmentType = corev1.SpxAttachmentType_OVS
				sxa.AttachmentOvs = &corev1.SpxAttachmentOvs{BridgeName: "br-new"}
				return sxa
			},
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				return staleDeletedAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{
					AttachmentType: cdbm.SpectrumXAttachmentTypeOVS,
					BridgeName:     cutil.GetPtr("br-old"),
					OvnNetworkName: cutil.GetPtr("net-old"),
				})
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, cutil.GetPtr("br-new"), sxa.BridgeName)
				assert.Nil(t, sxa.OvnNetworkName)
			},
		},
		{
			name:   "defers recently soft-deleted SpectrumX Attachment",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				deleteAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{})
				return nil
			},
		},
		{
			name:   "skips SpectrumX Attachment an Instance update is removing",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				createAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{Status: cdbm.SpectrumXAttachmentStatusDeleting})
				return nil
			},
		},
		{
			name:   "creates SpectrumX Attachment while an Instance update removes another one",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				createAttachment(t, ctx, f, cdbm.SpectrumXAttachmentCreateInput{DeviceInstance: 1, Status: cdbm.SpectrumXAttachmentStatusDeleting})
				return nil
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, 0, sxa.DeviceInstance)
			},
		},
		{
			name: "skips unknown SpectrumX Partition",
			config: func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment {
				sxa := physicalConfig(f)
				sxa.SpxPartitionId = &corev1.SpxPartitionId{Value: uuid.NewString()}
				return sxa
			},
		},
		{
			name:   "skips SpectrumX Partition owned by another Tenant",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				f.partition.TenantID = util.TestBuildTenant(t, f.dbSession, "other-tenant", "other-tenant-org", nil, f.user).ID
				updatePartition(t, ctx, f, "tenant_id")
				return nil
			},
		},
		{
			name:   "skips SpectrumX Partition on another Site",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				f.partition.SiteID = util.TestBuildSite(t, f.dbSession, f.ip, "other-site", cdbm.SiteStatusRegistered, nil, f.user).ID
				updatePartition(t, ctx, f, "site_id")
				return nil
			},
		},
		// The REST Partition stays Pending after Core creates it until Partition inventory
		// promotes it, while the Site can already report the attachment.
		{
			name:   "creates SpectrumX Attachment for a Partition that is not Ready yet",
			config: physicalConfig,
			setup: func(t *testing.T, ctx context.Context, f *spectrumXInventoryFixture) *cdbm.SpectrumXAttachment {
				f.partition.Status = cdbm.SpectrumXPartitionStatusPending
				updatePartition(t, ctx, f, "status")
				return nil
			},
			want: func(t *testing.T, f *spectrumXInventoryFixture, sxa *cdbm.SpectrumXAttachment) {
				assert.Equal(t, f.partition.ID, sxa.SpectrumXPartitionID)
			},
		},
		{
			name: "skips unsupported attachment type",
			config: func(f *spectrumXInventoryFixture) *corev1.InstanceSpxAttachment {
				sxa := physicalConfig(f)
				sxa.AttachmentType = corev1.SpxAttachmentType(99)
				return sxa
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			f := newSpectrumXInventoryFixture(t)
			var existing *cdbm.SpectrumXAttachment
			if tc.setup != nil {
				existing = tc.setup(t, ctx, f)
			}
			sxaDAO := cdbm.NewSpectrumXAttachmentDAO(f.dbSession)
			before, _, err := sxaDAO.GetAll(ctx, nil, cdbm.SpectrumXAttachmentFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)

			activity := ManageInstance{dbSession: f.dbSession}
			config := tc.config(f)
			sxa, err := activity.createOrUpdateSpectrumXAttachmentFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)

			after, _, err := sxaDAO.GetAll(ctx, nil, cdbm.SpectrumXAttachmentFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)
			if tc.want == nil {
				assert.Nil(t, sxa)
				assert.Equal(t, before, after)
				return
			}

			require.NotNil(t, sxa)
			assert.Equal(t, cdbm.SpectrumXAttachmentStatusPending, sxa.Status)
			assert.Equal(t, f.user.ID, sxa.CreatedBy)
			wantLen := len(before) + 1
			if existing != nil {
				assert.Equal(t, existing.ID, sxa.ID)
				if slices.ContainsFunc(before, func(b cdbm.SpectrumXAttachment) bool { return b.ID == existing.ID }) {
					wantLen = len(before)
				}
			}
			tc.want(t, f, sxa)
			require.Len(t, after, wantLen)

			repeated, err := activity.createOrUpdateSpectrumXAttachmentFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)
			require.NotNil(t, repeated)
			assert.Equal(t, sxa.ID, repeated.ID)
		})
	}
}

// nvLinkRecoveryFixture is an Instance with no NVLink Interfaces and a Ready NVLink Logical
// Partition owned by its Tenant.
type nvLinkRecoveryFixture struct {
	user      *cdbm.User
	ip        *cdbm.InfrastructureProvider
	site      *cdbm.Site
	tenant    *cdbm.Tenant
	partition *cdbm.NVLinkLogicalPartition
	instance  *cdbm.Instance
}

func newNVLinkRecoveryFixture(t *testing.T, ctx context.Context, dbSession *cdb.Session) *nvLinkRecoveryFixture {
	f := &nvLinkRecoveryFixture{}
	f.user = util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"test-org"}, []string{"admin"})
	f.ip = util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", "test-org", f.user)
	f.site = util.TestBuildSite(t, dbSession, f.ip, "test-site", cdbm.SiteStatusRegistered, nil, f.user)
	f.tenant = util.TestBuildTenant(t, dbSession, "test-tenant", "test-tenant-org", nil, f.user)
	vpc := util.TestBuildVpc(t, dbSession, f.ip, f.site, f.tenant, "test-vpc")
	f.partition = util.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp", nil, f.site, f.tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)

	f.instance = &cdbm.Instance{
		ID:                       uuid.New(),
		Name:                     "test-instance",
		TenantID:                 f.tenant.ID,
		InfrastructureProviderID: f.ip.ID,
		SiteID:                   f.site.ID,
		VpcID:                    vpc.ID,
		Labels:                   map[string]string{},
		Status:                   cdbm.InstanceStatusReady,
		CreatedBy:                f.user.ID,
	}
	f.instance.ControllerInstanceID = &f.instance.ID
	_, err := dbSession.DB.NewInsert().Model(f.instance).Exec(ctx)
	require.NoError(t, err)
	return f
}

func TestManageInstance_createOrUpdateNVLinkInterfaceFromSite(t *testing.T) {
	gpuConfig := func(partitionID uuid.UUID, deviceInstance uint32) *corev1.InstanceNVLinkGpuConfig {
		return &corev1.InstanceNVLinkGpuConfig{
			DeviceInstance:     deviceInstance,
			LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: partitionID.String()},
		}
	}
	createNVLinkInterface := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture, partitionID uuid.UUID, deviceInstance int, status string) *cdbm.NVLinkInterface {
		nvlifc, err := cdbm.NewNVLinkInterfaceDAO(dbSession).Create(ctx, nil, cdbm.NVLinkInterfaceCreateInput{
			InstanceID:               f.instance.ID,
			SiteID:                   f.site.ID,
			NVLinkLogicalPartitionID: partitionID,
			DeviceInstance:           deviceInstance,
			Status:                   status,
			CreatedBy:                f.user.ID,
		})
		require.NoError(t, err)
		return nvlifc
	}
	deleteNVLinkInterface := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
		nvlifc := createNVLinkInterface(t, ctx, dbSession, f, f.partition.ID, 0, cdbm.NVLinkInterfaceStatusDeleting)
		nvlifcDAO := cdbm.NewNVLinkInterfaceDAO(dbSession)
		_, err := nvlifcDAO.Update(ctx, nil, cdbm.NVLinkInterfaceUpdateInput{
			NVLinkInterfaceID: nvlifc.ID,
			GpuGUID:           cutil.GetPtr("a8f4c20500d71e9f"),
			NVLinkDomainID:    cutil.GetPtr(uuid.New()),
		})
		require.NoError(t, err)
		require.NoError(t, nvlifcDAO.Delete(ctx, nil, nvlifc.ID))
		return nvlifc
	}
	updatePartition := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, partition *cdbm.NVLinkLogicalPartition, column string) {
		_, err := dbSession.DB.NewUpdate().Model(partition).Column(column).WherePK().Exec(ctx)
		require.NoError(t, err)
	}

	tests := []struct {
		name   string
		config func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig
		// setup returns the existing or soft-deleted NVLink Interface the recovery should return, if any.
		setup func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface
		// want checks the recovered NVLink Interface; nil means recovery skips.
		want func(t *testing.T, f *nvLinkRecoveryFixture, nvlifc *cdbm.NVLinkInterface)
	}{
		{
			name:   "creates NVLink Interface for the reported partition and GPU",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 2) },
			want: func(t *testing.T, f *nvLinkRecoveryFixture, nvlifc *cdbm.NVLinkInterface) {
				assert.Equal(t, f.partition.ID, nvlifc.NVLinkLogicalPartitionID)
				assert.Equal(t, 2, nvlifc.DeviceInstance)
				assert.Equal(t, f.site.ID, nvlifc.SiteID)
			},
		},
		{
			name:   "returns active NVLink Interface for the same partition and GPU",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				return createNVLinkInterface(t, ctx, dbSession, f, f.partition.ID, 0, cdbm.NVLinkInterfaceStatusPending)
			},
			want: func(*testing.T, *nvLinkRecoveryFixture, *cdbm.NVLinkInterface) {},
		},
		{
			name:   "distinguishes NVLink Interfaces by partition and GPU",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				other := util.TestBuildNVLinkLogicalPartition(t, dbSession, "other-nvllp", nil, f.site, f.tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)
				createNVLinkInterface(t, ctx, dbSession, f, other.ID, 0, cdbm.NVLinkInterfaceStatusPending)
				createNVLinkInterface(t, ctx, dbSession, f, f.partition.ID, 1, cdbm.NVLinkInterfaceStatusPending)
				return nil
			},
			want: func(t *testing.T, f *nvLinkRecoveryFixture, nvlifc *cdbm.NVLinkInterface) {
				assert.Equal(t, f.partition.ID, nvlifc.NVLinkLogicalPartitionID)
				assert.Equal(t, 0, nvlifc.DeviceInstance)
			},
		},
		{
			name:   "restores stale soft-deleted NVLink Interface as Pending without its old GPU status",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				nvlifc := deleteNVLinkInterface(t, ctx, dbSession, f)
				util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.NVLinkInterface)(nil), nvlifc.ID)
				return nvlifc
			},
			want: func(t *testing.T, f *nvLinkRecoveryFixture, nvlifc *cdbm.NVLinkInterface) {
				assert.Nil(t, nvlifc.Deleted)
				assert.Nil(t, nvlifc.GpuGUID)
				assert.Nil(t, nvlifc.NVLinkDomainID)
			},
		},
		{
			name:   "defers recently soft-deleted NVLink Interface",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				deleteNVLinkInterface(t, ctx, dbSession, f)
				return nil
			},
		},
		{
			name:   "skips NVLink Interface an Instance update is removing",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				createNVLinkInterface(t, ctx, dbSession, f, f.partition.ID, 0, cdbm.NVLinkInterfaceStatusDeleting)
				return nil
			},
		},
		{
			name:   "creates NVLink Interface while an Instance update removes another one",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				createNVLinkInterface(t, ctx, dbSession, f, f.partition.ID, 1, cdbm.NVLinkInterfaceStatusDeleting)
				return nil
			},
			want: func(t *testing.T, f *nvLinkRecoveryFixture, nvlifc *cdbm.NVLinkInterface) {
				assert.Equal(t, f.partition.ID, nvlifc.NVLinkLogicalPartitionID)
				assert.Equal(t, 0, nvlifc.DeviceInstance)
			},
		},
		{
			name:   "skips unknown NVLink Logical Partition",
			config: func(*nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(uuid.New(), 0) },
		},
		{
			name:   "skips NVLink Logical Partition owned by another Tenant",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				f.partition.TenantID = util.TestBuildTenant(t, dbSession, "other-tenant", "other-tenant-org", nil, f.user).ID
				updatePartition(t, ctx, dbSession, f.partition, "tenant_id")
				return nil
			},
		},
		{
			name:   "skips NVLink Logical Partition on another Site",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				f.partition.SiteID = util.TestBuildSite(t, dbSession, f.ip, "other-site", cdbm.SiteStatusRegistered, nil, f.user).ID
				updatePartition(t, ctx, dbSession, f.partition, "site_id")
				return nil
			},
		},
		{
			name:   "creates NVLink Interface for a Partition that is not Ready yet",
			config: func(f *nvLinkRecoveryFixture) *corev1.InstanceNVLinkGpuConfig { return gpuConfig(f.partition.ID, 0) },
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *nvLinkRecoveryFixture) *cdbm.NVLinkInterface {
				f.partition.Status = cdbm.NVLinkLogicalPartitionStatusPending
				updatePartition(t, ctx, dbSession, f.partition, "status")
				return nil
			},
			want: func(t *testing.T, f *nvLinkRecoveryFixture, nvlifc *cdbm.NVLinkInterface) {
				assert.Equal(t, f.partition.ID, nvlifc.NVLinkLogicalPartitionID)
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			dbSession := util.TestInitDB(t)
			t.Cleanup(func() {
				dbSession.Close()
			})
			util.TestSetupSchema(t, dbSession)

			f := newNVLinkRecoveryFixture(t, ctx, dbSession)
			var existing *cdbm.NVLinkInterface
			if tc.setup != nil {
				existing = tc.setup(t, ctx, dbSession, f)
			}
			nvlifcDAO := cdbm.NewNVLinkInterfaceDAO(dbSession)
			before, _, err := nvlifcDAO.GetAll(ctx, nil, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)

			activity := ManageInstance{dbSession: dbSession}
			config := tc.config(f)
			nvlifc, err := activity.createOrUpdateNVLinkInterfaceFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)

			after, _, err := nvlifcDAO.GetAll(ctx, nil, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instance.ID}}, cdbp.PageInput{}, nil)
			require.NoError(t, err)
			if tc.want == nil {
				assert.Nil(t, nvlifc)
				assert.Equal(t, before, after)
				return
			}

			require.NotNil(t, nvlifc)
			assert.Equal(t, cdbm.NVLinkInterfaceStatusPending, nvlifc.Status)
			assert.Equal(t, f.user.ID, nvlifc.CreatedBy)
			wantLen := len(before) + 1
			if existing != nil {
				assert.Equal(t, existing.ID, nvlifc.ID)
				if slices.ContainsFunc(before, func(b cdbm.NVLinkInterface) bool { return b.ID == existing.ID }) {
					wantLen = len(before)
				}
			}
			tc.want(t, f, nvlifc)
			require.Len(t, after, wantLen)

			repeated, err := activity.createOrUpdateNVLinkInterfaceFromSite(ctx, nil, f.site, f.instance, config)
			require.NoError(t, err)
			require.NotNil(t, repeated)
			assert.Equal(t, nvlifc.ID, repeated.ID)
		})
	}
}

func TestSiteInstanceNetworkFromProto(t *testing.T) {
	vpcID := uuid.New()
	segmentID := uuid.New()
	prefixID := uuid.New()
	otherPrefixID := uuid.New()
	device := "BlueField"
	otherDevice := "ConnectX"
	requestedIP := "192.0.2.10"
	vpcSelection := func(familyMode corev1.InstanceInterfaceIpFamilyMode) *corev1.InstanceInterfaceConfig_Vpc {
		return &corev1.InstanceInterfaceConfig_Vpc{Vpc: &corev1.InstanceInterfaceVpcSelection{
			VpcId:      &corev1.VpcId{Value: vpcID.String()},
			FamilyMode: familyMode,
		}}
	}
	prefix := func(id uuid.UUID) *corev1.InstanceInterfaceConfig_VpcPrefixId {
		return &corev1.InstanceInterfaceConfig_VpcPrefixId{VpcPrefixId: &corev1.VpcPrefixId{Value: id.String()}}
	}
	segment := &corev1.InstanceInterfaceConfig_SegmentId{SegmentId: &corev1.NetworkSegmentId{Value: segmentID.String()}}

	tests := []struct {
		name    string
		network *corev1.InstanceNetworkConfig
		want    *siteInstanceNetwork
		wantErr string
	}{
		{
			name: "maps automatic network to its Controller VPC",
			network: &corev1.InstanceNetworkConfig{
				AutoConfig: &corev1.InstanceNetworkAutoConfig{VpcId: &corev1.VpcId{Value: vpcID.String()}},
			},
			want: &siteInstanceNetwork{autoNetwork: true, autoControllerVpcID: &vpcID},
		},
		{
			name: "maps legacy Network Segment field to a Site segment",
			network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{{
				FunctionType:     corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
				NetworkSegmentId: &corev1.NetworkSegmentId{Value: segmentID.String()},
			}}},
			want: &siteInstanceNetwork{primary: &siteInterface{
				input:     cdbm.InterfaceCreateInput{IsPhysical: true, Status: cdbm.InterfaceStatusPending},
				segmentID: &segmentID,
			}},
		},
		{
			name: "takes the first physical Interface without device info",
			network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{
				{FunctionType: corev1.InterfaceFunctionType_VIRTUAL_FUNCTION, NetworkDetails: prefix(otherPrefixID)},
				{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkDetails: prefix(prefixID), IpAddress: &requestedIP},
				{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkDetails: prefix(otherPrefixID)},
			}},
			want: &siteInstanceNetwork{primary: &siteInterface{input: cdbm.InterfaceCreateInput{
				VpcPrefixID:        &prefixID,
				IsPhysical:         true,
				RequestedIpAddress: &requestedIP,
				Status:             cdbm.InterfaceStatusPending,
			}}},
		},
		{
			name: "prefers the physical Interface on device instance 0",
			network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{
				{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkDetails: prefix(otherPrefixID), Device: &device, DeviceInstance: 1},
				{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkDetails: prefix(prefixID), Device: &device, DeviceInstance: 0},
			}},
			want: &siteInstanceNetwork{primary: &siteInterface{input: cdbm.InterfaceCreateInput{
				VpcPrefixID:    &prefixID,
				IsPhysical:     true,
				Device:         &device,
				DeviceInstance: cutil.GetPtr(0),
				Status:         cdbm.InterfaceStatusPending,
			}}},
		},
		{
			// REST creation keeps the last device instance 0 PF as the primary.
			name: "takes the last physical Interface on device instance 0",
			network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{
				{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkDetails: prefix(otherPrefixID), Device: &device, DeviceInstance: 0},
				{FunctionType: corev1.InterfaceFunctionType_PHYSICAL_FUNCTION, NetworkDetails: prefix(prefixID), Device: &otherDevice, DeviceInstance: 0},
			}},
			want: &siteInstanceNetwork{primary: &siteInterface{input: cdbm.InterfaceCreateInput{
				VpcPrefixID:    &prefixID,
				IsPhysical:     true,
				Device:         &otherDevice,
				DeviceInstance: cutil.GetPtr(0),
				Status:         cdbm.InterfaceStatusPending,
			}}},
		},
		{
			name: "takes the first Interface when none is physical",
			network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{
				{FunctionType: corev1.InterfaceFunctionType_VIRTUAL_FUNCTION, NetworkDetails: segment},
			}},
			want: &siteInstanceNetwork{primary: &siteInterface{
				input:     cdbm.InterfaceCreateInput{Status: cdbm.InterfaceStatusPending},
				segmentID: &segmentID,
			}},
		},
		{
			name: "rejects automatic and explicit interfaces together",
			network: &corev1.InstanceNetworkConfig{
				AutoConfig: &corev1.InstanceNetworkAutoConfig{VpcId: &corev1.VpcId{Value: vpcID.String()}},
				Interfaces: []*corev1.InstanceInterfaceConfig{{NetworkDetails: segment}},
			},
			wantErr: "both automatic and explicit",
		},
		{
			name: "rejects IPv6 configuration on the primary Interface",
			network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{{
				NetworkDetails:      segment,
				Ipv6InterfaceConfig: &corev1.InstanceInterfaceIpv6Config{},
			}}},
			wantErr: "IPv6 interface configuration is not supported",
		},
		{
			name: "rejects VPC selection without a family mode",
			network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{{
				FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
				NetworkDetails: vpcSelection(corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_UNSPECIFIED),
			}}},
			wantErr: "unsupported VPC IP family mode",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got, err := siteInstanceNetworkFromProto(tc.network)
			if tc.wantErr != "" {
				require.ErrorContains(t, err, tc.wantErr)
				assert.Nil(t, got)
				return
			}
			require.NoError(t, err)
			assert.Equal(t, tc.want, got)
		})
	}
}

func TestManageInstance_createOrUpdateInstanceFromSite(t *testing.T) {
	type fixture struct {
		user        *cdbm.User
		ip          *cdbm.InfrastructureProvider
		site        *cdbm.Site
		tenant      *cdbm.Tenant
		vpc         *cdbm.Vpc
		subnet      *cdbm.Subnet
		machine     *cdbm.Machine
		sshKeyGroup *cdbm.SSHKeyGroup
		instanceID  uuid.UUID
		reported    *corev1.Instance
		// existing is an active REST Instance with the reported ID that recovery must leave alone.
		existing      *cdbm.Instance
		wantName      string
		wantCreatedBy uuid.UUID
		// wantInstanceTypeID is the Instance Type the recovered Instance must carry.
		wantInstanceTypeID *uuid.UUID
		// wantDhcpOptionSetID is the DHCP Option Set the recovered Instance must boot from.
		wantDhcpOptionSetID *uuid.UUID
		// wantInterfaceNetworks are the Subnet or VPC IDs of the recovered Interfaces.
		wantInterfaceNetworks []uuid.UUID
		// oldInterfaceID is the Interface soft-deleted with the Instance.
		oldInterfaceID uuid.UUID
	}

	const reportedName = "site-instance"
	reportedMac := "02:00:00:00:00:01"

	buildReadyVpc := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, tenant *cdbm.Tenant, name string) *cdbm.Vpc {
		vpc := util.TestBuildVpc(t, dbSession, f.ip, f.site, tenant, name)
		vpc.Status = cdbm.VpcStatusReady
		// Keep Controller and REST IDs distinct so recovery must translate them.
		vpc.ControllerVpcID = cutil.GetPtr(uuid.New())
		_, err := dbSession.DB.NewUpdate().Model(vpc).Column("status", "controller_vpc_id").WherePK().Exec(ctx)
		require.NoError(t, err)
		return vpc
	}
	insertInstance := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, id, siteID uuid.UUID, name string, machineID *string) *cdbm.Instance {
		instance := &cdbm.Instance{
			ID:                       id,
			Name:                     name,
			TenantID:                 f.tenant.ID,
			InfrastructureProviderID: f.ip.ID,
			SiteID:                   siteID,
			VpcID:                    f.vpc.ID,
			MachineID:                machineID,
			ControllerInstanceID:     &id,
			Labels:                   map[string]string{},
			Status:                   cdbm.InstanceStatusReady,
			CreatedBy:                f.user.ID,
		}
		_, err := dbSession.DB.NewInsert().Model(instance).Exec(ctx)
		require.NoError(t, err)
		return instance
	}
	softDeleteInstance := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
		existing := insertInstance(t, ctx, dbSession, f, f.instanceID, f.site.ID, reportedName, &f.machine.ID)
		interfaceDAO := cdbm.NewInterfaceDAO(dbSession)
		oldIfc, err := interfaceDAO.Create(ctx, nil, cdbm.InterfaceCreateInput{
			InstanceID: existing.ID, SubnetID: &f.subnet.ID, IsPhysical: true, Status: cdbm.InterfaceStatusReady, CreatedBy: f.user.ID,
		})
		require.NoError(t, err)
		require.NoError(t, interfaceDAO.Delete(ctx, nil, oldIfc.ID))
		require.NoError(t, cdbm.NewInstanceDAO(dbSession).Delete(ctx, nil, existing.ID))
		f.oldInterfaceID = oldIfc.ID
		f.wantCreatedBy = f.user.ID
	}
	softDeleteStaleInstance := func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
		softDeleteInstance(t, ctx, dbSession, f)
		util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Instance)(nil), f.instanceID)
		util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Interface)(nil), f.oldInterfaceID)
	}
	vpcSelection := func(vpc *cdbm.Vpc, functionType corev1.InterfaceFunctionType) *corev1.InstanceInterfaceConfig {
		return &corev1.InstanceInterfaceConfig{
			FunctionType: functionType,
			NetworkDetails: &corev1.InstanceInterfaceConfig_Vpc{Vpc: &corev1.InstanceInterfaceVpcSelection{
				VpcId:      &corev1.VpcId{Value: vpc.ControllerVpcID.String()},
				FamilyMode: corev1.InstanceInterfaceIpFamilyMode_INSTANCE_INTERFACE_IP_FAMILY_MODE_IPV4_ONLY,
			}},
		}
	}

	bootFromDhcpOptionSet := func(f *fixture, id uuid.UUID) {
		f.reported.Config.Os = &corev1.InstanceOperatingSystemConfig{
			Variant: &corev1.InstanceOperatingSystemConfig_External{External: &corev1.ExternalBoot{
				DhcpOptionSetId: &corev1.DhcpOptionSetId{Value: id.String()},
			}},
		}
	}

	tests := []struct {
		name          string
		setup         func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture)
		inventory     func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func())
		wantRecovered bool
	}{
		{
			name:          "creates missing Instance and assigns its Machine",
			wantRecovered: true,
		},
		{
			name: "resolves VPC selection by Controller VPC ID",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				f.reported.Config.Network.Interfaces[0] = vpcSelection(f.vpc, corev1.InterfaceFunctionType_PHYSICAL_FUNCTION)
				f.wantInterfaceNetworks = []uuid.UUID{f.vpc.ID}
			},
			wantRecovered: true,
		},
		{
			name: "inventory defers a missing Instance until it can recover every reported child with it",
			inventory: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func()) {
				ibID := uuid.New()
				ibGUID := cutil.GetPtr("1070fd0300bd43ad")
				f.reported.Config.Infiniband = &corev1.InstanceInfinibandConfig{IbInterfaces: []*corev1.InstanceIBInterfaceConfig{{
					IbPartitionId: &corev1.IBPartitionId{Value: ibID.String()},
					Device:        "MT2910 Family [ConnectX-7]",
					FunctionType:  corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
				}}}
				f.reported.Status.Infiniband = &corev1.InstanceInfinibandStatus{
					ConfigsSynced: corev1.SyncState_SYNCED,
					IbInterfaces:  []*corev1.InstanceIBInterfaceStatus{{Guid: ibGUID}},
				}
				nv := util.TestBuildNVLinkLogicalPartition(t, dbSession, "test-nvllp", nil, f.site, f.tenant, cdbm.NVLinkLogicalPartitionStatusReady, false)
				nvID := &corev1.NVLinkLogicalPartitionId{Value: nv.ID.String()}
				f.reported.Config.Nvlink = &corev1.InstanceNVLinkConfig{GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{{LogicalPartitionId: nvID}}}
				f.reported.Status.Nvlink = &corev1.InstanceNVLinkStatus{
					ConfigsSynced: corev1.SyncState_SYNCED,
					GpuStatuses:   []*corev1.InstanceNVLinkGpuStatus{{LogicalPartitionId: nvID, GpuGuid: cutil.GetPtr("a8f4c20500d71e9f")}},
				}
				spx := util.TestBuildSpectrumXPartition(t, dbSession, "test-spx", f.site, f.tenant, cutil.GetPtr(42), cdbm.SpectrumXPartitionStatusReady, false)
				f.reported.Config.Spxconfig = &corev1.InstanceSpxConfig{SpxAttachments: []*corev1.InstanceSpxAttachment{{
					SpxPartitionId: &corev1.SpxPartitionId{Value: spx.ID.String()},
					Device:         testSpectrumXDevice,
					AttachmentType: corev1.SpxAttachmentType_Physical,
				}}}
				f.reported.Status.SpxStatus = &corev1.InstanceSpxStatus{
					ConfigsSynced:      corev1.SyncState_SYNCED,
					AttachmentStatuses: []*corev1.InstanceSpxAttachmentStatus{{MacAddr: cutil.GetPtr("02:00:00:00:00:02")}},
				}

				getIB := func() []cdbm.InfiniBandInterface {
					rows, _, err := cdbm.NewInfiniBandInterfaceDAO(dbSession).GetAll(ctx, nil, cdbm.InfiniBandInterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}}, cdbp.PageInput{}, nil)
					require.NoError(t, err)
					return rows
				}
				getNVAndSpectrumXIDs := func() [2]uuid.UUID {
					nvRows, _, err := cdbm.NewNVLinkInterfaceDAO(dbSession).GetAll(ctx, nil, cdbm.NVLinkInterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}}, cdbp.PageInput{}, nil)
					require.NoError(t, err)
					require.Len(t, nvRows, 1)
					assert.Equal(t, nv.ID, nvRows[0].NVLinkLogicalPartitionID)
					assert.Equal(t, cdbm.NVLinkInterfaceStatusReady, nvRows[0].Status)

					spxRows, _, err := cdbm.NewSpectrumXAttachmentDAO(dbSession).GetAll(ctx, nil, cdbm.SpectrumXAttachmentFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}}, cdbp.PageInput{}, nil)
					require.NoError(t, err)
					require.Len(t, spxRows, 1)
					assert.Equal(t, spx.ID, spxRows[0].SpectrumXPartitionID)
					assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, spxRows[0].Status)
					return [2]uuid.UUID{nvRows[0].ID, spxRows[0].ID}
				}

				// An Instance PATCH would remove from the Site the InfiniBand Interface REST cannot
				// recover yet, so no part of the Instance is recovered.
				report()
				instances, _, err := cdbm.NewInstanceDAO(dbSession).GetAll(ctx, nil, cdbm.InstanceFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}}, cdbp.PageInput{}, nil)
				require.NoError(t, err)
				require.Empty(t, instances, "the missing InfiniBand Partition must defer Instance recovery")
				machine, err := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, f.machine.ID, nil, false)
				require.NoError(t, err)
				require.False(t, machine.IsAssigned)
				interfaces, _, err := cdbm.NewInterfaceDAO(dbSession).GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}}, cdbp.PageInput{}, nil)
				require.NoError(t, err)
				require.Empty(t, interfaces)

				partition := util.TestBuildInfiniBandPartition(t, dbSession, "test-ib", f.site, f.tenant, &ibID, cdbm.InfiniBandPartitionStatusReady, false)
				report()
				rows := getIB()
				require.Len(t, rows, 1)
				assert.Equal(t, partition.ID, rows[0].InfiniBandPartitionID)
				assert.Equal(t, ibGUID, rows[0].GUID)
				assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, rows[0].Status)
				childIDs := getNVAndSpectrumXIDs()

				util.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.Instance)(nil))
				report()
				assert.Equal(t, childIDs, getNVAndSpectrumXIDs())
			},
			wantRecovered: true,
		},
		{
			name:          "undeletes stale soft-deleted Instance and its Interface",
			setup:         softDeleteStaleInstance,
			wantRecovered: true,
		},
		{
			// An Instance PATCH sends these stored fields back to the Site.
			name: "undeleted Instance takes its boot source and Network Security Group from the Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				softDeleteStaleInstance(t, ctx, dbSession, f)
				storedNsg := util.TestBuildNetworkSecurityGroup(t, dbSession, "stored-nsg", f.site, f.tenant, cdbm.NetworkSecurityGroupStatusReady, f.user)
				_, err := dbSession.DB.NewUpdate().Model((*cdbm.Instance)(nil)).WhereAllWithDeleted().Where("id = ?", f.instanceID).
					Set("network_security_group_id = ?", storedNsg.ID).
					Set("ipxe_script = ?", "#!ipxe\nexit").
					Set("user_data = ?", "#cloud-config").
					Exec(ctx)
				require.NoError(t, err)

				reportedNsg := util.TestBuildNetworkSecurityGroup(t, dbSession, "reported-nsg", f.site, f.tenant, cdbm.NetworkSecurityGroupStatusReady, f.user)
				f.reported.Config.NetworkSecurityGroupId = &reportedNsg.ID
				dos, err := cdbm.NewDhcpOptionSetDAO(dbSession).Create(ctx, nil, cdbm.DhcpOptionSetCreateInput{
					Name: "boot-options", TenantOrg: f.tenant.Org, SiteID: f.site.ID, TenantID: f.tenant.ID,
					Status: cdbm.DhcpOptionSetStatusReady, CreatedBy: f.user.ID,
				})
				require.NoError(t, err)
				bootFromDhcpOptionSet(f, dos.ID)
				f.wantDhcpOptionSetID = &dos.ID
			},
			inventory: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func()) {
				report()
				recovered, err := cdbm.NewInstanceDAO(dbSession).GetByID(ctx, nil, f.instanceID, nil, false)
				require.NoError(t, err)
				assert.Equal(t, f.reported.Config.NetworkSecurityGroupId, recovered.NetworkSecurityGroupID)
				assert.Nil(t, recovered.IpxeScript)
				assert.Nil(t, recovered.UserData)
			},
			wantRecovered: true,
		},
		{
			// Interface recovery reads the stored mode, so a stale automatic mode would defer the Instance.
			name: "undeleted Instance takes its network mode from the Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				softDeleteStaleInstance(t, ctx, dbSession, f)
				_, err := dbSession.DB.NewUpdate().Model((*cdbm.Instance)(nil)).WhereAllWithDeleted().Where("id = ?", f.instanceID).
					Set("auto_network = ?", true).
					Exec(ctx)
				require.NoError(t, err)
			},
			inventory: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func()) {
				report()
				recovered, err := cdbm.NewInstanceDAO(dbSession).GetByID(ctx, nil, f.instanceID, nil, false)
				require.NoError(t, err)
				assert.False(t, recovered.AutoNetwork)
			},
			wantRecovered: true,
		},
		{
			// Core reports Unknown until a DPU observes the config. Without the row, an Instance
			// PATCH would remove the service from the Site.
			name: "recovers a configured DPU Extension Service the Site reports as Unknown as Pending",
			inventory: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func()) {
				service := util.TestBuildDpuExtensionService(t, dbSession, "test-service", f.site, f.tenant, cdbm.DpuExtensionServiceServiceTypeDpfHelmChart, cutil.GetPtr("1.0.0"), nil, []string{"1.0.0"}, cdbm.DpuExtensionServiceStatusReady, f.user)
				f.reported.Config.DpuExtensionServices = &corev1.InstanceDpuExtensionServicesConfig{ServiceConfigs: []*corev1.InstanceDpuExtensionServiceConfig{{
					ServiceId: service.ID.String(), Version: "1.0.0",
				}}}
				f.reported.Status.DpuExtensionServices = &corev1.InstanceDpuExtensionServicesStatus{DpuExtensionServices: []*corev1.InstanceDpuExtensionServiceStatus{{
					ServiceId: service.ID.String(), Version: "1.0.0", DeploymentStatus: corev1.DpuExtensionServiceDeploymentStatus_DPU_EXTENSION_SERVICE_UNKNOWN,
				}}}

				report()
				deployments, _, err := cdbm.NewDpuExtensionServiceDeploymentDAO(dbSession).GetAll(ctx, nil, cdbm.DpuExtensionServiceDeploymentFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}}, cdbp.PageInput{}, nil)
				require.NoError(t, err)
				require.Len(t, deployments, 1)
				assert.Equal(t, service.ID, deployments[0].DpuExtensionServiceID)
				assert.Equal(t, cdbm.DpuExtensionServiceDeploymentStatusPending, deployments[0].Status)
			},
			wantRecovered: true,
		},
		{
			name: "suffixes stored name of an undeleted Instance that conflicts with an active Instance",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				softDeleteStaleInstance(t, ctx, dbSession, f)
				insertInstance(t, ctx, dbSession, f, uuid.New(), f.site.ID, reportedName, nil)
				f.wantName = fmt.Sprintf("%s-recovered-%s", reportedName, f.instanceID.String()[:8])
			},
			wantRecovered: true,
		},
		{
			name:  "defers recently soft-deleted Instance",
			setup: softDeleteInstance,
		},
		{
			name: "defers Instance while its Machine is locked by another Instance operation",
			inventory: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func()) {
				tx, err := cdb.BeginTx(ctx, dbSession, nil)
				require.NoError(t, err)
				require.NoError(t, tx.AcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(f.machine.ID), false))
				report()
				count, err := cdbm.NewInstanceDAO(dbSession).GetCount(ctx, nil, cdbm.InstanceFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}})
				require.NoError(t, err)
				assert.Zero(t, count)

				require.NoError(t, tx.Rollback())
				report()
			},
			wantRecovered: true,
		},
		{
			// The inventory read the Site before its deletion, and Site teardown may already have
			// listed the Instances it deletes.
			name: "skips Instance whose Site was deleted after the inventory lookup",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				require.NoError(t, cdbm.NewSiteDAO(dbSession).Delete(ctx, nil, f.site.ID))
			},
		},
		{
			name: "skips Instance whose VPC has a DPS power resource group",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				_, err := dbSession.DB.NewUpdate().Model((*cdbm.Vpc)(nil)).Where("id = ?", f.vpc.ID).
					Set("power_resource_group = ?", "test-power-group").
					Exec(ctx)
				require.NoError(t, err)
			},
		},
		{
			// The metadata sync would push stored labels back to the Site, and a stale pending
			// update would make inventory record an update the Site never applied.
			name: "undeleted Instance clears stored labels and pending update the Site does not report",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				softDeleteStaleInstance(t, ctx, dbSession, f)
				_, err := dbSession.DB.NewUpdate().Model((*cdbm.Instance)(nil)).WhereAllWithDeleted().Where("id = ?", f.instanceID).
					Set("labels = ?", cdbm.Labels{"stored": "label"}).
					Set("is_update_pending = ?", true).
					Exec(ctx)
				require.NoError(t, err)
			},
			inventory: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func()) {
				report()
				recovered, err := cdbm.NewInstanceDAO(dbSession).GetByID(ctx, nil, f.instanceID, nil, false)
				require.NoError(t, err)
				assert.Empty(t, recovered.Labels)
				assert.False(t, recovered.IsUpdatePending)

				util.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.Instance)(nil))
				report()
				details, _, err := cdbm.NewStatusDetailDAO(dbSession).GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{f.instanceID.String()}}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)})
				require.NoError(t, err)
				for _, detail := range details {
					require.NotNil(t, detail.Message)
					assert.NotEqual(t, "Instance updates have successfully been applied", *detail.Message)
				}
			},
			wantRecovered: true,
		},
		{
			// Inventory sends REST metadata to the Site, so keeping the stored values would undo
			// changes made on the Site after the REST delete.
			name: "undeleted Instance takes its metadata from the Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				softDeleteStaleInstance(t, ctx, dbSession, f)
				_, err := dbSession.DB.NewUpdate().Model((*cdbm.Instance)(nil)).WhereAllWithDeleted().Where("id = ?", f.instanceID).
					Set("description = ?", "stored description").
					Set("labels = ?", cdbm.Labels{"stored": "label"}).
					Exec(ctx)
				require.NoError(t, err)
				f.reported.Metadata = &corev1.Metadata{
					Name:        "site-renamed",
					Description: "site description",
					Labels:      []*corev1.Label{{Key: "site", Value: cutil.GetPtr("label")}},
				}
				f.wantName = "site-renamed"
			},
			inventory: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture, report func()) {
				report()
				recovered, err := cdbm.NewInstanceDAO(dbSession).GetByID(ctx, nil, f.instanceID, nil, false)
				require.NoError(t, err)
				require.NotNil(t, recovered.Description)
				assert.Equal(t, "site description", *recovered.Description)
				assert.Equal(t, map[string]string{"site": "label"}, recovered.Labels)
			},
			wantRecovered: true,
		},
		{
			name: "skips Instance already created in REST",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				f.existing = insertInstance(t, ctx, dbSession, f, f.instanceID, f.site.ID, reportedName, nil)
			},
		},
		{
			// REST creation by Machine ID stores no Instance Type, so it does not count against
			// the Instance Type allocation.
			name: "leaves Instance Type unset when Site reports none",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				instanceType := util.TestBuildInstanceType(t, dbSession, f.ip, f.site, "test-instance-type")
				f.machine.InstanceTypeID = &instanceType.ID
				_, err := dbSession.DB.NewUpdate().Model(f.machine).Column("instance_type_id").WherePK().Exec(ctx)
				require.NoError(t, err)
			},
			wantRecovered: true,
		},
		{
			name: "keeps the Instance Type the Site reports",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				instanceType := util.TestBuildInstanceType(t, dbSession, f.ip, f.site, "test-instance-type")
				f.machine.InstanceTypeID = &instanceType.ID
				_, err := dbSession.DB.NewUpdate().Model(f.machine).Column("instance_type_id").WherePK().Exec(ctx)
				require.NoError(t, err)
				f.reported.InstanceTypeId = cutil.GetPtr(instanceType.ID.String())
				f.wantInstanceTypeID = &instanceType.ID
			},
			wantRecovered: true,
		},
		{
			// REST and Core keep the Instance Type from creation, so a different one means a
			// different allocation.
			name: "skips undeleted Instance whose Instance Type differs from the Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				softDeleteStaleInstance(t, ctx, dbSession, f)
				instanceType := util.TestBuildInstanceType(t, dbSession, f.ip, f.site, "test-instance-type")
				f.machine.InstanceTypeID = &instanceType.ID
				_, err := dbSession.DB.NewUpdate().Model(f.machine).Column("instance_type_id").WherePK().Exec(ctx)
				require.NoError(t, err)
				f.reported.InstanceTypeId = cutil.GetPtr(instanceType.ID.String())
			},
		},
		{
			// An Instance PATCH requires the association, and a Templated iPXE Operating System
			// re-enters Syncing during an artifact update.
			name: "recovers Instance booting an Image Operating System associated with the Site in any status",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				os := util.TestBuildImageOperatingSystem(t, dbSession, nil, &f.tenant.ID, "test-os", f.tenant.Org, nil, cdbm.OperatingSystemStatusReady)
				util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os.ID, f.site.ID, cdbm.OperatingSystemSiteAssociationStatusSyncing, "1", false)
				f.reported.Config.Os = &corev1.InstanceOperatingSystemConfig{
					Variant: &corev1.InstanceOperatingSystemConfig_OsImageId{OsImageId: &corev1.UUID{Value: os.ID.String()}},
				}
			},
			wantRecovered: true,
		},
		{
			name: "skips Instance whose Operating System is not associated with the Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				os := util.TestBuildImageOperatingSystem(t, dbSession, nil, &f.tenant.ID, "test-os", f.tenant.Org, nil, cdbm.OperatingSystemStatusReady)
				f.reported.Config.Os = &corev1.InstanceOperatingSystemConfig{
					Variant: &corev1.InstanceOperatingSystemConfig_OsImageId{OsImageId: &corev1.UUID{Value: os.ID.String()}},
				}
			},
		},
		{
			// REST sends only Templated iPXE Operating Systems as an Operating System ID.
			name: "skips Instance whose Operating System type does not match its boot config",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				os := util.TestBuildImageOperatingSystem(t, dbSession, nil, &f.tenant.ID, "test-os", f.tenant.Org, nil, cdbm.OperatingSystemStatusReady)
				util.TestBuildImageOperatingSystemSiteAssociation(t, dbSession, os.ID, f.site.ID, cdbm.OperatingSystemSiteAssociationStatusSynced, "1", false)
				f.reported.Config.Os = &corev1.InstanceOperatingSystemConfig{
					Variant: &corev1.InstanceOperatingSystemConfig_OperatingSystemId{OperatingSystemId: &corev1.OperatingSystemId{Value: os.ID.String()}},
				}
			},
		},
		{
			// Core reports the old Interfaces until it promotes a staged update.
			name: "defers Instance whose network configuration is unsynced",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				f.reported.Status.Network.ConfigsSynced = corev1.SyncState_PENDING
			},
		},
		{
			name: "skips Instance ID that exists on another Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				otherSite := util.TestBuildSite(t, dbSession, f.ip, "other-site", cdbm.SiteStatusRegistered, nil, f.user)
				insertInstance(t, ctx, dbSession, f, f.instanceID, otherSite.ID, reportedName, nil)
			},
		},
		{
			name: "skips Machine already used by another Instance",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				insertInstance(t, ctx, dbSession, f, uuid.New(), f.site.ID, "other-instance", &f.machine.ID)
			},
		},
		{
			name: "skips unknown Tenant",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				f.reported.Config.Tenant.TenantOrganizationId = "unknown-tenant-org"
			},
		},
		{
			name: "skips unknown Machine",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				f.reported.MachineId = &corev1.MachineId{Id: "unknown-machine"}
			},
		},
		{
			name: "recovers Interfaces in secondary and cross-Tenant VPCs",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				secondaryVpc := buildReadyVpc(t, ctx, dbSession, f, f.tenant, "secondary-vpc")
				otherTenant := util.TestBuildTenant(t, dbSession, "other-tenant", "other-tenant-org", nil, f.user)
				otherTenantVpc := buildReadyVpc(t, ctx, dbSession, f, otherTenant, "other-tenant-vpc")
				f.reported.Config.Network.Interfaces = []*corev1.InstanceInterfaceConfig{
					vpcSelection(secondaryVpc, corev1.InterfaceFunctionType_VIRTUAL_FUNCTION),
					vpcSelection(f.vpc, corev1.InterfaceFunctionType_PHYSICAL_FUNCTION),
					vpcSelection(otherTenantVpc, corev1.InterfaceFunctionType_VIRTUAL_FUNCTION),
				}
				f.reported.Status.Network.Interfaces = []*corev1.InstanceInterfaceStatus{
					{MacAddress: &reportedMac}, {MacAddress: &reportedMac}, {MacAddress: &reportedMac},
				}
				f.wantInterfaceNetworks = []uuid.UUID{secondaryVpc.ID, f.vpc.ID, otherTenantVpc.ID}
			},
			wantRecovered: true,
		},
		{
			name: "skips primary Interface in another Tenant's VPC",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				otherTenant := util.TestBuildTenant(t, dbSession, "other-tenant", "other-tenant-org", nil, f.user)
				otherTenantVpc := buildReadyVpc(t, ctx, dbSession, f, otherTenant, "other-tenant-vpc")
				f.reported.Config.Network.Interfaces[0] = vpcSelection(otherTenantVpc, corev1.InterfaceFunctionType_PHYSICAL_FUNCTION)
			},
		},
		{
			name: "skips Instance terminating on Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				f.reported.Status.Tenant.State = corev1.TenantState_TERMINATING
			},
		},
		{
			name: "suffixes name that conflicts with an active Instance",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				insertInstance(t, ctx, dbSession, f, uuid.New(), f.site.ID, reportedName, nil)
				f.wantName = fmt.Sprintf("%s-recovered-%s", reportedName, f.instanceID.String()[:8])
			},
			wantRecovered: true,
		},
		{
			// The suffixed name must stay within the 256 characters Core accepts.
			name: "trims a conflicting name of the maximum length to fit the suffix",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				longName := strings.Repeat("a", 256)
				f.reported.Metadata.Name = longName
				insertInstance(t, ctx, dbSession, f, uuid.New(), f.site.ID, longName, nil)
				f.wantName = fmt.Sprintf("%s-recovered-%s", longName[:237], f.instanceID.String()[:8])
			},
			wantRecovered: true,
		},
		{
			name: "recovers the DHCP Option Set the Instance boots from",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				dos, err := cdbm.NewDhcpOptionSetDAO(dbSession).Create(ctx, nil, cdbm.DhcpOptionSetCreateInput{
					Name: "boot-options", TenantOrg: f.tenant.Org, SiteID: f.site.ID, TenantID: f.tenant.ID,
					Status: cdbm.DhcpOptionSetStatusReady, CreatedBy: f.user.ID,
				})
				require.NoError(t, err)
				bootFromDhcpOptionSet(f, dos.ID)
				f.wantDhcpOptionSetID = &dos.ID
			},
			wantRecovered: true,
		},
		{
			// The DHCP Option Set inventory creates the set, so a later inventory retries.
			name: "defers Instance whose DHCP Option Set is not in REST",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				bootFromDhcpOptionSet(f, uuid.New())
			},
		},
		{
			// The SSH Key Group inventory recovers the association, so a later inventory retries.
			name: "defers Instance whose SSH Key Group is not associated with the Site",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				unassociated := util.TestBuildSSHKeyGroup(t, dbSession, "unassociated-ssh-key-group", f.tenant.Org, nil, f.tenant.ID, nil, cdbm.SSHKeyGroupStatusSynced, f.user.ID)
				f.reported.Config.Tenant.TenantKeysetIds = append(f.reported.Config.Tenant.TenantKeysetIds, unassociated.ID.String())
			},
		},
		{
			// Interface recovery cannot tell these apart, so the parent waits instead of
			// being recovered without them.
			name: "skips Instance with device-less Interfaces that select the same VPC",
			setup: func(t *testing.T, ctx context.Context, dbSession *cdb.Session, f *fixture) {
				f.reported.Config.Network.Interfaces = []*corev1.InstanceInterfaceConfig{
					vpcSelection(f.vpc, corev1.InterfaceFunctionType_PHYSICAL_FUNCTION),
					vpcSelection(f.vpc, corev1.InterfaceFunctionType_VIRTUAL_FUNCTION),
				}
				f.reported.Status.Network.Interfaces = []*corev1.InstanceInterfaceStatus{
					{MacAddress: &reportedMac}, {MacAddress: &reportedMac},
				}
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			dbSession := util.TestInitDB(t)
			t.Cleanup(func() {
				dbSession.Close()
			})
			util.TestSetupSchema(t, dbSession)

			f := &fixture{instanceID: uuid.New(), wantName: reportedName}
			f.user = util.TestBuildUser(t, dbSession, uuid.NewString(), []string{"test-org"}, []string{"admin"})
			f.ip = util.TestBuildInfrastructureProvider(t, dbSession, "test-provider", "test-org", f.user)
			f.site = util.TestBuildSite(t, dbSession, f.ip, "test-site", cdbm.SiteStatusRegistered, nil, f.user)
			f.tenant = util.TestBuildTenant(t, dbSession, "test-tenant", "test-tenant-org", nil, f.user)
			f.vpc = buildReadyVpc(t, ctx, dbSession, f, f.tenant, "test-vpc")
			segmentID := uuid.New()
			f.subnet = util.TestBuildSubnet(t, dbSession, f.tenant, f.vpc, "test-subnet", cdbm.SubnetStatusReady, &segmentID)
			f.wantInterfaceNetworks = []uuid.UUID{f.subnet.ID}
			f.machine = util.TestBuildMachine(t, dbSession, f.ip.ID, f.site.ID, nil, cutil.GetPtr(false), cdbm.MachineStatusReady)
			f.sshKeyGroup = util.TestBuildSSHKeyGroup(t, dbSession, "test-ssh-key-group", f.tenant.Org, nil, f.tenant.ID, nil, cdbm.SSHKeyGroupStatusSynced, f.user.ID)
			util.TestBuildSSHKeyGroupSiteAssociation(t, dbSession, f.sshKeyGroup.ID, f.site.ID, nil, cdbm.SSHKeyGroupSiteAssociationStatusSynced, f.user.ID)
			f.wantCreatedBy = f.site.ID
			f.reported = &corev1.Instance{
				Id:        &corev1.InstanceId{Value: f.instanceID.String()},
				MachineId: &corev1.MachineId{Id: f.machine.ID},
				Metadata:  &corev1.Metadata{Name: reportedName},
				Config: &corev1.InstanceConfig{
					Tenant: &corev1.TenantConfig{
						TenantOrganizationId: f.tenant.Org,
						TenantKeysetIds:      []string{f.sshKeyGroup.ID.String()},
					},
					Network: &corev1.InstanceNetworkConfig{Interfaces: []*corev1.InstanceInterfaceConfig{{
						FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
						NetworkDetails: &corev1.InstanceInterfaceConfig_SegmentId{SegmentId: &corev1.NetworkSegmentId{Value: segmentID.String()}},
					}}},
				},
				Status: &corev1.InstanceStatus{
					Tenant: &corev1.InstanceTenantStatus{State: corev1.TenantState_READY},
					Network: &corev1.InstanceNetworkStatus{
						ConfigsSynced: corev1.SyncState_SYNCED,
						Interfaces: []*corev1.InstanceInterfaceStatus{
							{MacAddress: &reportedMac, Addresses: []string{"192.0.2.10"}},
						},
					},
				},
			}
			if tc.setup != nil {
				tc.setup(t, ctx, dbSession, f)
			}

			activity := ManageInstance{dbSession: dbSession}
			// A recovered name that differs from the Site's is pushed back to the Site.
			workflowRun := &tmocks.WorkflowRun{}
			workflowRun.On("GetID").Return("test-workflow-id").Maybe()
			siteClient := &tmocks.Client{}
			siteClient.On("ExecuteWorkflow", mock.Anything, mock.Anything, "UpdateInstance", mock.Anything).Return(workflowRun, nil).Maybe()
			tSiteClientPool := testTemporalSiteClientPool(t)
			tSiteClientPool.IDClientMap[f.site.ID.String()] = siteClient
			manager := NewManageInstance(dbSession, tSiteClientPool, &tmocks.Client{}, config.GetTestConfig())
			report := func() {
				_, err := manager.UpdateInstancesInDB(ctx, f.site.ID, &corev1.InstanceInventory{Instances: []*corev1.Instance{f.reported}})
				require.NoError(t, err)
			}

			// Inventory reconciles the status of the children recovered with the Instance, so
			// recovered cases run a full inventory pass.
			var got *cdbm.Instance
			switch {
			case tc.inventory != nil:
				tc.inventory(t, ctx, dbSession, f, report)
			case tc.wantRecovered:
				report()
			default:
				got = activity.createOrUpdateInstanceFromSite(ctx, f.site, f.reported)
			}

			instanceDAO := cdbm.NewInstanceDAO(dbSession)
			active, _, err := instanceDAO.GetAll(ctx, nil, cdbm.InstanceFilterInput{
				InstanceIDs: []uuid.UUID{f.instanceID}, SiteIDs: []uuid.UUID{f.site.ID},
			}, cdbp.PageInput{}, nil)
			require.NoError(t, err)
			machine, err := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, f.machine.ID, nil, false)
			require.NoError(t, err)

			if !tc.wantRecovered {
				assert.Nil(t, got)
				if f.existing != nil {
					require.Len(t, active, 1)
					assert.True(t, f.existing.Updated.Equal(active[0].Updated))
				} else {
					assert.Empty(t, active)
				}
				assert.False(t, machine.IsAssigned)
				assert.Equal(t, cdbm.MachineStatusReady, machine.Status)
				return
			}

			require.Len(t, active, 1)
			recovered := active[0]
			assert.Equal(t, f.wantName, recovered.Name)
			assert.Equal(t, f.tenant.ID, recovered.TenantID)
			assert.Equal(t, f.vpc.ID, recovered.VpcID)
			assert.Equal(t, f.wantCreatedBy, recovered.CreatedBy)
			assert.Equal(t, f.wantInstanceTypeID, recovered.InstanceTypeID)
			assert.Equal(t, f.wantDhcpOptionSetID, recovered.DhcpOptionSetID)
			assert.Equal(t, cdbm.InstanceStatusReady, recovered.Status)
			require.NotNil(t, recovered.MachineID)
			assert.Equal(t, f.machine.ID, *recovered.MachineID)
			require.NotNil(t, recovered.ControllerInstanceID)
			assert.Equal(t, f.instanceID, *recovered.ControllerInstanceID)
			assert.True(t, machine.IsAssigned)
			assert.Equal(t, cdbm.MachineStatusInUse, machine.Status)

			interfaceDAO := cdbm.NewInterfaceDAO(dbSession)
			assertChildren := func(t *testing.T) {
				interfaces, _, ierr := interfaceDAO.GetAll(ctx, nil, cdbm.InterfaceFilterInput{InstanceIDs: []uuid.UUID{f.instanceID}}, cdbp.PageInput{}, nil)
				require.NoError(t, ierr)
				networks := []uuid.UUID{}
				for _, ifc := range interfaces {
					if ifc.SubnetID != nil {
						networks = append(networks, *ifc.SubnetID)
					} else {
						require.NotNil(t, ifc.VpcID)
						networks = append(networks, *ifc.VpcID)
					}
					assert.Equal(t, cdbm.InterfaceStatusReady, ifc.Status)
					require.NotNil(t, ifc.MacAddress)
					assert.Equal(t, reportedMac, *ifc.MacAddress)
				}
				assert.ElementsMatch(t, f.wantInterfaceNetworks, networks)
				if f.oldInterfaceID != uuid.Nil {
					require.Len(t, interfaces, 1)
					assert.Equal(t, f.oldInterfaceID, interfaces[0].ID, "recovery must undelete the Interface deleted with the Instance")
				}

				associations, _, aerr := cdbm.NewSSHKeyGroupInstanceAssociationDAO(dbSession).GetAll(ctx, nil, cdbm.SSHKeyGroupInstanceAssociationFilterInput{
					InstanceIDs: []uuid.UUID{f.instanceID},
				}, cdbp.PageInput{}, nil)
				require.NoError(t, aerr)
				require.Len(t, associations, 1)
				assert.Equal(t, f.sshKeyGroup.ID, associations[0].SSHKeyGroupID)
			}
			assertChildren(t)

			// A later inventory reconciles the recovered Instance and must not recreate its children.
			util.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.Instance)(nil))
			report()
			assertChildren(t)
		})
	}
}

// Metrics tests with various statusDetails scenarios

// Test Instance Metrics - CREATE operations
func Test_InstanceMetrics_Create_PendingToReady(t *testing.T) {
	// Case 1: pending -> ready (should emit metric with duration t2-t1)
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageInstanceLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testInstanceID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour) // Use past time to avoid conflicts
	t1 := baseTime
	t2 := baseTime.Add(100 * time.Millisecond)
	expectedDuration := t2.Sub(t1)

	// t1: pending
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusPending, nil, t1)

	// t2: ready
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusReady, nil, t2)

	// Process create event
	ctx := context.Background()
	err := lifecycleMetrics.RecordInstanceStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testInstanceID, Created: &t2},
	})
	assert.NoError(t, err)

	// Verify metric was emitted with correct duration
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_instance_operation_latency_seconds", 1, map[string]string{
		"operation_type": "create",
		"from_status":    cdbm.InstanceStatusPending,
		"to_status":      cdbm.InstanceStatusReady,
	}, expectedDuration)
}

func Test_InstanceMetrics_Create_PendingErrorReady(t *testing.T) {
	// Case 2: pending -> error -> ready (should emit metric with duration t3-t1)
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageInstanceLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testInstanceID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                             // pending
	t2 := baseTime.Add(50 * time.Millisecond)  // error
	t3 := baseTime.Add(100 * time.Millisecond) // ready
	expectedDuration := t3.Sub(t1)             // t3-t1

	// t1: pending
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusPending, nil, t1)

	// t2: error
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusError, nil, t2)

	// t3: ready
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusReady, nil, t3)

	// Process create event
	ctx := context.Background()
	err := lifecycleMetrics.RecordInstanceStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testInstanceID, Created: &t3},
	})
	assert.NoError(t, err)

	// Verify metric was emitted with correct duration
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_instance_operation_latency_seconds", 1, map[string]string{
		"operation_type": "create",
		"from_status":    cdbm.InstanceStatusPending,
		"to_status":      cdbm.InstanceStatusReady,
	}, expectedDuration)
}

func Test_InstanceMetrics_Create_ReadyErrorReady(t *testing.T) {
	// Case 3: pending -> ready -> error -> ready (should NOT emit metric - duplicate ready)
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageInstanceLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testInstanceID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                             // pending (initial state)
	t2 := baseTime.Add(50 * time.Millisecond)  // ready
	t3 := baseTime.Add(100 * time.Millisecond) // error
	t4 := baseTime.Add(150 * time.Millisecond) // ready (duplicate)

	// t1: pending (initial state)
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusPending, nil, t1)

	// t2: ready
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusReady, nil, t2)

	// t3: error
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusError, nil, t3)

	// t4: ready (duplicate)
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusReady, nil, t4)

	// Process create event
	ctx := context.Background()
	err := lifecycleMetrics.RecordInstanceStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testInstanceID, Created: &t4},
	})
	assert.NoError(t, err)

	// Verify NO metric was emitted (duplicate ready status)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_instance_operation_latency_seconds", 0, nil, 0)
}

// Test Instance Metrics - DELETE operations
func Test_InstanceMetrics_Delete_TerminatingOnly(t *testing.T) {
	// Case 1: terminating (should emit metric with duration now-t1)
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageInstanceLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testInstanceID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                                     // terminating started
	deleteTime := baseTime.Add(200 * time.Millisecond) // delete happened 200ms later
	expectedDuration := deleteTime.Sub(t1)

	// t1: terminating
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusTerminating, nil, t1)

	// Process delete event
	ctx := context.Background()
	err := lifecycleMetrics.RecordInstanceStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testInstanceID, Deleted: &deleteTime},
	})
	assert.NoError(t, err)

	// Verify metric was emitted with correct duration
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_instance_operation_latency_seconds", 1, map[string]string{
		"operation_type": "delete",
		"from_status":    cdbm.InstanceStatusTerminating,
		"to_status":      cdbm.InstanceStatusTerminated,
	}, expectedDuration)
}

func Test_InstanceMetrics_Delete_MultipleTerminating(t *testing.T) {
	// Case 2: terminating -> terminating -> terminating (should emit metric with duration now-t1)
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageInstanceLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testInstanceID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime                                     // first terminating
	t2 := baseTime.Add(50 * time.Millisecond)          // second terminating
	t3 := baseTime.Add(100 * time.Millisecond)         // third terminating
	deleteTime := baseTime.Add(300 * time.Millisecond) // delete happened
	expectedDuration := deleteTime.Sub(t1)             // should use first terminating timestamp

	// t1: terminating
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusTerminating, nil, t1)

	// t2: terminating
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusTerminating, nil, t2)

	// t3: terminating
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusTerminating, nil, t3)

	// Process delete event
	ctx := context.Background()
	err := lifecycleMetrics.RecordInstanceStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testInstanceID, Deleted: &deleteTime},
	})
	assert.NoError(t, err)

	// Verify metric was emitted (should use first terminating timestamp, duration 300ms)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_instance_operation_latency_seconds", 1, map[string]string{
		"operation_type": "delete",
		"from_status":    cdbm.InstanceStatusTerminating,
		"to_status":      cdbm.InstanceStatusTerminated,
	}, expectedDuration)
}

func Test_InstanceMetrics_Delete_NoTerminating(t *testing.T) {
	// Case 3: ready (no terminating, should NOT emit metric)
	dbSession := util.TestInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)

	site := util.TestSetupSite(t, dbSession)
	reg := prometheus.NewRegistry()
	lifecycleMetrics := NewManageInstanceLifecycleMetrics(reg, dbSession, "nico_rest_workflow")
	testInstanceID := uuid.New()

	// Set precise timestamps
	baseTime := time.Now().Add(-1 * time.Hour)
	t1 := baseTime
	deleteTime := baseTime.Add(100 * time.Millisecond)

	// t1: ready (no terminating status)
	util.TestBuildStatusDetailWithTime(t, dbSession, testInstanceID.String(), cdbm.InstanceStatusReady, nil, t1)

	// Process delete event
	ctx := context.Background()
	err := lifecycleMetrics.RecordInstanceStatusTransitionMetrics(ctx, site.ID, []cwm.InventoryObjectLifecycleEvent{
		{ObjectID: testInstanceID, Deleted: &deleteTime},
	})
	assert.NoError(t, err)

	// Verify NO metric was emitted (no terminating status found)
	util.TestAssertMetricExistsTimes(t, reg, "nico_rest_workflow_instance_operation_latency_seconds", 0, nil, 0)
}

const testSpectrumXDevice = "NVIDIA BlueField-3 B3140L E-Series FHHL SuperNIC"

type spectrumXInventoryFixture struct {
	dbSession *cdb.Session
	manager   ManageInstance
	user      *cdbm.User
	ip        *cdbm.InfrastructureProvider
	site      *cdbm.Site
	tenant    *cdbm.Tenant
	instance  *cdbm.Instance
	partition *cdbm.SpectrumXPartition
	sxaDAO    cdbm.SpectrumXAttachmentDAO
}

func newSpectrumXInventoryFixture(t *testing.T) *spectrumXInventoryFixture {
	t.Helper()
	ctx := context.Background()

	dbSession := util.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	util.TestSetupSchema(t, dbSession)

	ipOrg := "test-provider-org-1"
	ipu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{ipOrg}, []string{"FORGE_PROVIDER_ADMIN"})
	ip := util.TestBuildInfrastructureProvider(t, dbSession, "testIP", ipOrg, ipu)

	tnOrg := "test-tenant-org-1"
	tnu := util.TestBuildUser(t, dbSession, uuid.NewString(), []string{tnOrg}, []string{"FORGE_TENANT_ADMIN"})
	tenant := util.TestBuildTenant(t, dbSession, "Test Tenant", tnOrg, nil, tnu)

	site := util.TestBuildSite(t, dbSession, ip, "testSite", cdbm.SiteStatusRegistered, nil, ipu)
	vpc := util.TestBuildVpc(t, dbSession, ip, site, tenant, "testVpc")
	machine := util.TestBuildMachine(t, dbSession, ip.ID, site.ID, cutil.GetPtr("mcTypeTest"), cutil.GetPtr(true), cdbm.MachineStatusReady)
	allocation := util.TestBuildAllocation(t, dbSession, ip, tenant, site, "testAllocation")
	instanceType := util.TestBuildInstanceType(t, dbSession, ip, site, "testInstanceType")
	_ = util.TestBuildAllocationContraints(t, dbSession, allocation, cdbm.AllocationResourceTypeInstanceType, instanceType.ID, cdbm.AllocationConstraintTypeReserved, 5, ipu)
	operatingSystem := util.TestBuildOperatingSystem(t, dbSession, "testOS")

	instance, err := cdbm.NewInstanceDAO(dbSession).Create(ctx, nil, cdbm.InstanceCreateInput{
		Name:                     "test-instance",
		TenantID:                 tenant.ID,
		InfrastructureProviderID: ip.ID,
		SiteID:                   site.ID,
		InstanceTypeID:           &instanceType.ID,
		VpcID:                    vpc.ID,
		MachineID:                &machine.ID,
		ControllerInstanceID:     cutil.GetPtr(uuid.New()),
		Hostname:                 cutil.GetPtr("test.com"),
		OperatingSystemID:        cutil.GetPtr(operatingSystem.ID),
		IpxeScript:               cutil.GetPtr("ipxe"),
		Status:                   cdbm.InstanceStatusReady,
		PowerStatus:              cutil.GetPtr(cdbm.InstancePowerStatusBootCompleted),
		CreatedBy:                tnu.ID,
	})
	require.NoError(t, err)

	// The activity skips an Instance touched more recently than the inventory it is
	// processing, so backdate it or none of the attachment branches are reached.
	past := time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval) * 2)
	_, err = dbSession.DB.Exec("UPDATE instance SET updated = ? WHERE id = ?", past, instance.ID.String())
	require.NoError(t, err)

	partition := util.TestBuildSpectrumXPartition(t, dbSession, "east-west-net", site, tenant, cutil.GetPtr(10200), cdbm.SpectrumXPartitionStatusReady, false)

	return &spectrumXInventoryFixture{
		dbSession: dbSession,
		manager:   NewManageInstance(dbSession, testTemporalSiteClientPool(t), &tmocks.Client{}, config.GetTestConfig()),
		user:      tnu,
		ip:        ip,
		site:      site,
		tenant:    tenant,
		instance:  instance,
		partition: partition,
		sxaDAO:    cdbm.NewSpectrumXAttachmentDAO(dbSession),
	}
}

// attachment inserts a SpectrumXAttachment row for the fixture's Instance and Partition.
func (f *spectrumXInventoryFixture) attachment(t *testing.T, deviceInstance int, status string) *cdbm.SpectrumXAttachment {
	t.Helper()
	return f.typedAttachment(t, deviceInstance, cdbm.SpectrumXAttachmentTypePhysical, status)
}

// typedAttachment inserts a row with an explicit attachment type, which the cases covering
// type-sensitive matching need.
func (f *spectrumXInventoryFixture) typedAttachment(t *testing.T, deviceInstance int, attachmentType cdbm.SpectrumXAttachmentType, status string) *cdbm.SpectrumXAttachment {
	t.Helper()
	return util.TestBuildSpectrumXAttachment(t, f.dbSession, f.instance.ID, f.site.ID, f.partition.ID, testSpectrumXDevice, deviceInstance, attachmentType, status, false)
}

// age backdates `updated` past the stale inventory threshold, which is the gate the
// attachment deletion sweep sits behind.
func (f *spectrumXInventoryFixture) age(t *testing.T, attachmentID uuid.UUID) {
	t.Helper()
	past := time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval) * 2)
	_, err := f.dbSession.DB.Exec("UPDATE spectrumx_attachment SET updated = ? WHERE id = ?", past, attachmentID.String())
	require.NoError(t, err)
}

func (f *spectrumXInventoryFixture) get(t *testing.T, attachmentID uuid.UUID) *cdbm.SpectrumXAttachment {
	t.Helper()
	sxa, err := f.sxaDAO.Get(context.Background(), nil, attachmentID, nil)
	require.NoError(t, err)
	return sxa
}

// reportInventory drives one UpdateInstancesInDB iteration with the given SpectrumX config
// and status, keyed on the fixture Partition's controller ID.
func (f *spectrumXInventoryFixture) reportInventory(t *testing.T, deviceInstances []uint32, statuses []*corev1.InstanceSpxAttachmentStatus, syncState corev1.SyncState) error {
	t.Helper()

	entries := []reportedAttachment{}
	for _, di := range deviceInstances {
		entries = append(entries, reportedAttachment{deviceInstance: di, attachmentType: corev1.SpxAttachmentType_Physical})
	}
	return f.reportAttachments(t, entries, statuses, syncState)
}

// reportedAttachment is one entry of a reported SpectrumX config.
type reportedAttachment struct {
	deviceInstance uint32
	attachmentType corev1.SpxAttachmentType
	// ovs, when set, is reported as the attachment_ovs config. A nil OvnNetworkName
	// within it reports the OVN network name as absent.
	ovs *corev1.SpxAttachmentOvs
}

// reportAttachments drives one UpdateInstancesInDB iteration with fully specified attachment
// entries, so a case can report a type that differs from the persisted row.
func (f *spectrumXInventoryFixture) reportAttachments(t *testing.T, entries []reportedAttachment, statuses []*corev1.InstanceSpxAttachmentStatus, syncState corev1.SyncState) error {
	t.Helper()

	attachments := []*corev1.InstanceSpxAttachment{}
	for _, entry := range entries {
		attachments = append(attachments, &corev1.InstanceSpxAttachment{
			SpxPartitionId: &corev1.SpxPartitionId{Value: f.partition.ID.String()},
			Device:         testSpectrumXDevice,
			DeviceInstance: entry.deviceInstance,
			AttachmentType: entry.attachmentType,
			AttachmentOvs:  entry.ovs,
		})
	}

	controllerInstance := &corev1.Instance{
		Id: &corev1.InstanceId{Value: f.instance.ControllerInstanceID.String()},
		Config: &corev1.InstanceConfig{
			Spxconfig: &corev1.InstanceSpxConfig{SpxAttachments: attachments},
		},
		Status: &corev1.InstanceStatus{
			SpxStatus: &corev1.InstanceSpxStatus{
				AttachmentStatuses: statuses,
				ConfigsSynced:      syncState,
			},
		},
	}

	_, err := f.manager.UpdateInstancesInDB(context.Background(), f.site.ID, &corev1.InstanceInventory{
		InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
		Timestamp:       timestamppb.Now(),
		Instances:       []*corev1.Instance{controllerInstance},
		InventoryPage: &corev1.InventoryPage{
			TotalPages: 1, CurrentPage: 1, PageSize: 1, TotalItems: 1,
			ItemIds: []string{f.instance.ControllerInstanceID.String()},
		},
	})
	return err
}

// TestUpdateInstancesInDB_SpectrumXAttachmentReconciliation covers the attachment branches
// the Instance inventory activity owns. Each case reloads the persisted row after the
// iteration, because status, MAC and IP are the only observable effects.
func TestUpdateInstancesInDB_SpectrumXAttachmentReconciliation(t *testing.T) {
	t.Run("a synced attachment records its MAC and IP and becomes Ready", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		sxa := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusPending)

		require.NoError(t, fx.reportInventory(t, []uint32{0}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55"), IpAddress: cutil.GetPtr("192.0.2.15")},
		}, corev1.SyncState_SYNCED))

		persisted := fx.get(t, sxa.ID)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, persisted.Status)
		require.NotNil(t, persisted.MacAddress)
		assert.Equal(t, "00:11:22:33:44:55", *persisted.MacAddress)
		require.NotNil(t, persisted.IPAddress)
		assert.Equal(t, "192.0.2.15", *persisted.IPAddress)
	})

	// An unsynced config means the Site has accepted the attachment but not applied it,
	// so the addresses can be recorded while the status stays Pending.
	t.Run("an unsynced attachment records addresses but stays Pending", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		sxa := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusPending)

		require.NoError(t, fx.reportInventory(t, []uint32{0}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55")},
		}, corev1.SyncState_PENDING))

		persisted := fx.get(t, sxa.ID)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusPending, persisted.Status)
		require.NotNil(t, persisted.MacAddress)
		assert.Equal(t, "00:11:22:33:44:55", *persisted.MacAddress)
	})

	// Config and status attachments are index-aligned by Core. A truncated status list
	// must not shift another attachment's MAC onto this row.
	t.Run("a status list shorter than the config list leaves the unmatched row alone", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		first := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusPending)
		second := fx.attachment(t, 1, cdbm.SpectrumXAttachmentStatusPending)

		require.NoError(t, fx.reportInventory(t, []uint32{0, 1}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55"), IpAddress: cutil.GetPtr("192.0.2.15")},
		}, corev1.SyncState_SYNCED))

		firstPersisted := fx.get(t, first.ID)
		require.NotNil(t, firstPersisted.MacAddress)
		assert.Equal(t, "00:11:22:33:44:55", *firstPersisted.MacAddress)

		secondPersisted := fx.get(t, second.ID)
		assert.Nil(t, secondPersisted.MacAddress, "the second attachment has no reported status, so it must stay empty")
		assert.Nil(t, secondPersisted.IPAddress)
	})

	t.Run("a Deleting attachment is removed once the Site config no longer carries it", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		sxa := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusDeleting)
		fx.age(t, sxa.ID)

		require.NoError(t, fx.reportInventory(t, nil, nil, corev1.SyncState_SYNCED))

		_, err := fx.sxaDAO.Get(context.Background(), nil, sxa.ID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
	})

	// A row marked Deleting moments ago has not had time to reach the Site, so this
	// inventory cycle may predate the request.
	t.Run("a freshly marked Deleting attachment survives the cycle", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		sxa := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusDeleting)

		require.NoError(t, fx.reportInventory(t, nil, nil, corev1.SyncState_SYNCED))

		assert.Equal(t, cdbm.SpectrumXAttachmentStatusDeleting, fx.get(t, sxa.ID).Status)
	})

	// A Ready attachment the Site still reports must not be swept just because another
	// attachment on the same Instance is being deleted.
	t.Run("deleting one attachment leaves the others in place", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		keep := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusReady)
		remove := fx.attachment(t, 1, cdbm.SpectrumXAttachmentStatusDeleting)
		fx.age(t, remove.ID)

		require.NoError(t, fx.reportInventory(t, []uint32{0}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55")},
		}, corev1.SyncState_SYNCED))

		assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, fx.get(t, keep.ID).Status)

		_, err := fx.sxaDAO.Get(context.Background(), nil, remove.ID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

		remaining, total, err := fx.sxaDAO.GetAll(context.Background(), nil, cdbm.SpectrumXAttachmentFilterInput{
			InstanceIDs: []uuid.UUID{fx.instance.ID},
		}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		require.NoError(t, err)
		assert.Equal(t, 1, total)
		require.Len(t, remaining, 1)
		assert.Equal(t, keep.ID, remaining[0].ID)
	})

	// A synced report says some attachment synced, not that this one is gone, and the stale
	// threshold only ages the row. While the Site still reports the retiring attachment its
	// row has to stay, since dropping it also drops the Partition's last link to a live
	// Instance that the REST deletion guard counts.
	t.Run("keeps a retiring attachment the Site still reports", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		keep := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusReady)
		remove := fx.attachment(t, 1, cdbm.SpectrumXAttachmentStatusDeleting)
		fx.age(t, remove.ID)

		require.NoError(t, fx.reportInventory(t, []uint32{0, 1}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55")},
			{MacAddr: cutil.GetPtr("00:11:22:33:44:66")},
		}, corev1.SyncState_SYNCED))

		assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, fx.get(t, keep.ID).Status)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusDeleting, fx.get(t, remove.ID).Status,
			"the row must survive while the Site still reports the attachment")
	})

	t.Run("removes a retiring duplicate when an active row owns the Site report", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		active := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusReady)
		duplicate := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusDeleting)
		fx.age(t, duplicate.ID)

		require.NoError(t, fx.reportInventory(t, []uint32{0}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55")},
		}, corev1.SyncState_SYNCED))

		assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, fx.get(t, active.ID).Status)
		_, err := fx.sxaDAO.Get(context.Background(), nil, duplicate.ID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)
	})

	t.Run("recovers an attachment the Site reports and REST does not have", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)

		require.NoError(t, fx.reportInventory(t, []uint32{0}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55"), IpAddress: cutil.GetPtr("192.0.2.15")},
		}, corev1.SyncState_SYNCED))

		sxas, _, err := fx.sxaDAO.GetAll(context.Background(), nil, cdbm.SpectrumXAttachmentFilterInput{
			InstanceIDs: []uuid.UUID{fx.instance.ID},
		}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		require.NoError(t, err)
		require.Len(t, sxas, 1)
		assert.Equal(t, fx.partition.ID, sxas[0].SpectrumXPartitionID)
		assert.Equal(t, 0, sxas[0].DeviceInstance)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, sxas[0].Status)
		assert.Equal(t, cutil.GetPtr("00:11:22:33:44:55"), sxas[0].MacAddress)
		assert.Equal(t, cutil.GetPtr("192.0.2.15"), sxas[0].IPAddress)
	})

	// The only reported attachment is recovered in the same pass that retires the row the Site
	// dropped. Neither may wait on the other, or both stay stuck on every later pass.
	t.Run("recovers a reported attachment and retires another the Site dropped", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		remove := fx.attachment(t, 1, cdbm.SpectrumXAttachmentStatusDeleting)
		fx.age(t, remove.ID)

		require.NoError(t, fx.reportInventory(t, []uint32{0}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55")},
		}, corev1.SyncState_SYNCED))

		_, err := fx.sxaDAO.Get(context.Background(), nil, remove.ID, nil)
		assert.ErrorIs(t, err, cdb.ErrDoesNotExist)

		sxas, _, err := fx.sxaDAO.GetAll(context.Background(), nil, cdbm.SpectrumXAttachmentFilterInput{
			InstanceIDs: []uuid.UUID{fx.instance.ID},
		}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		require.NoError(t, err)
		require.Len(t, sxas, 1)
		assert.Equal(t, 0, sxas[0].DeviceInstance)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, sxas[0].Status)
	})

	// The Site keeps reporting an attachment until it applies the update that removes it, so
	// recovery must not hand the Deleting row back to be marked Ready.
	t.Run("does not revive an attachment an Instance update is removing", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		sxa := fx.attachment(t, 0, cdbm.SpectrumXAttachmentStatusDeleting)

		require.NoError(t, fx.reportInventory(t, []uint32{0}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55")},
		}, corev1.SyncState_SYNCED))

		persisted := fx.get(t, sxa.ID)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusDeleting, persisted.Status)

		_, total, err := fx.sxaDAO.GetAll(context.Background(), nil, cdbm.SpectrumXAttachmentFilterInput{
			InstanceIDs: []uuid.UUID{fx.instance.ID},
		}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
		require.NoError(t, err)
		assert.Equal(t, 1, total, "no second row may be created for the same attachment")
	})

	// Changing the attachment type retires the old row and creates a new one sharing the
	// Partition, device and device instance, so a stale report for the retired Physical
	// attachment must not be applied to its OVS replacement.
	t.Run("does not apply a report of another attachment type", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		sxa := fx.typedAttachment(t, 0, cdbm.SpectrumXAttachmentTypeOVS, cdbm.SpectrumXAttachmentStatusPending)

		require.NoError(t, fx.reportAttachments(t, []reportedAttachment{
			{deviceInstance: 0, attachmentType: corev1.SpxAttachmentType_Physical},
		}, []*corev1.InstanceSpxAttachmentStatus{
			{MacAddr: cutil.GetPtr("00:11:22:33:44:55")},
		}, corev1.SyncState_SYNCED))

		persisted := fx.get(t, sxa.ID)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusPending, persisted.Status)
		assert.Nil(t, persisted.MacAddress, "a Physical report must not supply the OVS attachment's MAC")
	})

	// attachment_ovs is client-owned config echoed back whole, so an omitted
	// ovn_network_name means the mapping was removed. The row must drop the stale value
	// rather than carry it forward and re-send it to Core on a later unrelated PATCH,
	// even as the rest of the OVS config (the bridge) is applied and the row goes Ready.
	t.Run("clears a removed OVN network name while applying the rest of an OVS config", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		sxa := fx.typedAttachment(t, 0, cdbm.SpectrumXAttachmentTypeOVS, cdbm.SpectrumXAttachmentStatusPending)
		_, err := fx.sxaDAO.Update(context.Background(), nil, cdbm.SpectrumXAttachmentUpdateInput{
			SpectrumXAttachmentID: sxa.ID,
			BridgeName:            cutil.GetPtr("br-spx0"),
			OvnNetworkName:        cutil.GetPtr("net-old"),
		})
		require.NoError(t, err)

		require.NoError(t, fx.reportAttachments(t, []reportedAttachment{
			{deviceInstance: 0, attachmentType: corev1.SpxAttachmentType_OVS, ovs: &corev1.SpxAttachmentOvs{BridgeName: "br-new"}},
		}, []*corev1.InstanceSpxAttachmentStatus{
			{},
		}, corev1.SyncState_SYNCED))

		persisted := fx.get(t, sxa.ID)
		assert.Equal(t, cdbm.SpectrumXAttachmentStatusReady, persisted.Status)
		require.NotNil(t, persisted.BridgeName)
		assert.Equal(t, "br-new", *persisted.BridgeName, "the reported bridge must be applied")
		assert.Nil(t, persisted.OvnNetworkName, "an omitted ovn_network_name must clear the stale persisted value")
	})
}

// TestUpdateInstancesInDB_InfiniBandInterfaceReconciliation covers the InfiniBand Interface branch
// of the Instance inventory activity, on the SpectrumX fixture's Site and Instance.
func TestUpdateInstancesInDB_InfiniBandInterfaceReconciliation(t *testing.T) {
	// Config and status Interfaces are index-aligned by Core. A truncated status list must not
	// panic the activity or shift another Interface's GUID onto this row.
	t.Run("a status list shorter than the config list leaves the unmatched Interface alone", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		ctx := context.Background()
		const device = "MT2910 Family [ConnectX-7]"
		partition := util.TestBuildInfiniBandPartition(t, fx.dbSession, "ib-partition", fx.site, fx.tenant, cutil.GetPtr(uuid.New()), cdbm.InfiniBandPartitionStatusReady, false)
		first := util.TestBuildInfiniBandInterface(t, fx.dbSession, fx.instance.ID, fx.site.ID, partition.ID, device, 0, true, nil, cdbm.InfiniBandInterfaceStatusPending, false)
		second := util.TestBuildInfiniBandInterface(t, fx.dbSession, fx.instance.ID, fx.site.ID, partition.ID, device, 1, true, nil, cdbm.InfiniBandInterfaceStatusPending, false)

		configs := []*corev1.InstanceIBInterfaceConfig{}
		for _, ibi := range []*cdbm.InfiniBandInterface{first, second} {
			configs = append(configs, &corev1.InstanceIBInterfaceConfig{
				Device:         device,
				DeviceInstance: uint32(ibi.DeviceInstance),
				FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
				IbPartitionId:  &corev1.IBPartitionId{Value: partition.ControllerIBPartitionID.String()},
			})
		}

		_, err := fx.manager.UpdateInstancesInDB(ctx, fx.site.ID, &corev1.InstanceInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			Timestamp:       timestamppb.Now(),
			Instances: []*corev1.Instance{{
				Id:     &corev1.InstanceId{Value: fx.instance.ControllerInstanceID.String()},
				Config: &corev1.InstanceConfig{Infiniband: &corev1.InstanceInfinibandConfig{IbInterfaces: configs}},
				Status: &corev1.InstanceStatus{Infiniband: &corev1.InstanceInfinibandStatus{
					IbInterfaces:  []*corev1.InstanceIBInterfaceStatus{{Guid: cutil.GetPtr("1070fd0300bd43ad")}},
					ConfigsSynced: corev1.SyncState_SYNCED,
				}},
			}},
			InventoryPage: &corev1.InventoryPage{
				TotalPages: 1, CurrentPage: 1, PageSize: 1, TotalItems: 1,
				ItemIds: []string{fx.instance.ControllerInstanceID.String()},
			},
		})
		require.NoError(t, err)

		ibiDAO := cdbm.NewInfiniBandInterfaceDAO(fx.dbSession)
		firstPersisted, err := ibiDAO.GetByID(ctx, nil, first.ID, nil)
		require.NoError(t, err)
		require.NotNil(t, firstPersisted.GUID)
		assert.Equal(t, "1070fd0300bd43ad", *firstPersisted.GUID)
		assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, firstPersisted.Status)

		secondPersisted, err := ibiDAO.GetByID(ctx, nil, second.ID, nil)
		require.NoError(t, err)
		assert.Nil(t, secondPersisted.GUID, "the second Interface has no reported status, so it must stay empty")
		assert.Equal(t, cdbm.InfiniBandInterfaceStatusPending, secondPersisted.Status)
	})

	const device = "MT2910 Family [ConnectX-7]"
	const guid = "1070fd0300bd43ad"

	// newPartition builds a Ready InfiniBand Partition for the SpectrumX fixture's Tenant.
	newPartition := func(t *testing.T, fx *spectrumXInventoryFixture) *cdbm.InfiniBandPartition {
		return util.TestBuildInfiniBandPartition(t, fx.dbSession, "ib-partition", fx.site, fx.tenant, cutil.GetPtr(uuid.New()), cdbm.InfiniBandPartitionStatusReady, false)
	}
	physical := func(partition *cdbm.InfiniBandPartition, deviceInstance uint32) *corev1.InstanceIBInterfaceConfig {
		return &corev1.InstanceIBInterfaceConfig{
			Device:         device,
			DeviceInstance: deviceInstance,
			FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
			IbPartitionId:  &corev1.IBPartitionId{Value: partition.ControllerIBPartitionID.String()},
		}
	}
	addInterface := func(t *testing.T, fx *spectrumXInventoryFixture, partition *cdbm.InfiniBandPartition, deviceInstance int, status string) *cdbm.InfiniBandInterface {
		return util.TestBuildInfiniBandInterface(t, fx.dbSession, fx.instance.ID, fx.site.ID, partition.ID, device, deviceInstance, true, nil, status, false)
	}
	age := func(t *testing.T, fx *spectrumXInventoryFixture, ibifc *cdbm.InfiniBandInterface) {
		_, err := fx.dbSession.DB.Exec("UPDATE infiniband_interface SET updated = ? WHERE id = ?", time.Now().Add(-time.Duration(cutil.DefaultInventoryReceiptInterval)*2), ibifc.ID.String())
		require.NoError(t, err)
	}
	report := func(t *testing.T, fx *spectrumXInventoryFixture, configs []*corev1.InstanceIBInterfaceConfig, statuses []*corev1.InstanceIBInterfaceStatus, syncState corev1.SyncState) []cdbm.InfiniBandInterface {
		ctx := context.Background()
		_, err := fx.manager.UpdateInstancesInDB(ctx, fx.site.ID, &corev1.InstanceInventory{
			InventoryStatus: corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS,
			Timestamp:       timestamppb.Now(),
			Instances: []*corev1.Instance{{
				Id:     &corev1.InstanceId{Value: fx.instance.ControllerInstanceID.String()},
				Config: &corev1.InstanceConfig{Infiniband: &corev1.InstanceInfinibandConfig{IbInterfaces: configs}},
				Status: &corev1.InstanceStatus{Infiniband: &corev1.InstanceInfinibandStatus{IbInterfaces: statuses, ConfigsSynced: syncState}},
			}},
			InventoryPage: &corev1.InventoryPage{
				TotalPages: 1, CurrentPage: 1, PageSize: 1, TotalItems: 1,
				ItemIds: []string{fx.instance.ControllerInstanceID.String()},
			},
		})
		require.NoError(t, err)
		ibifcs, _, err := cdbm.NewInfiniBandInterfaceDAO(fx.dbSession).GetAll(ctx, nil, cdbm.InfiniBandInterfaceFilterInput{InstanceIDs: []uuid.UUID{fx.instance.ID}}, cdbp.PageInput{}, nil)
		require.NoError(t, err)
		return ibifcs
	}
	bothGUIDs := []*corev1.InstanceIBInterfaceStatus{{PfGuid: cutil.GetPtr(guid), Guid: cutil.GetPtr(guid)}}

	t.Run("recovers an Interface the Site reports and REST does not have", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		partition := newPartition(t, fx)

		ibifcs := report(t, fx, []*corev1.InstanceIBInterfaceConfig{physical(partition, 0)}, bothGUIDs, corev1.SyncState_SYNCED)

		require.Len(t, ibifcs, 1)
		assert.Equal(t, partition.ID, ibifcs[0].InfiniBandPartitionID)
		assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, ibifcs[0].Status)
		assert.Equal(t, cutil.GetPtr(guid), ibifcs[0].PhysicalGUID)
		assert.Equal(t, cutil.GetPtr(guid), ibifcs[0].GUID)
	})

	// Core reports no virtual function ID, so the function type alone keeps a virtual function
	// that replaces a recovered physical function on the same slot from matching its row.
	t.Run("a virtual function on a recovered physical function's slot gets its own row", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		partition := newPartition(t, fx)
		recovered := report(t, fx, []*corev1.InstanceIBInterfaceConfig{physical(partition, 0)}, bothGUIDs, corev1.SyncState_SYNCED)
		require.Len(t, recovered, 1)
		virtual := physical(partition, 0)
		virtual.FunctionType = corev1.InterfaceFunctionType_VIRTUAL_FUNCTION
		const virtualGUID = "1070fd0300bd43ae"

		ibifcs := report(t, fx, []*corev1.InstanceIBInterfaceConfig{virtual},
			[]*corev1.InstanceIBInterfaceStatus{{PfGuid: cutil.GetPtr(guid), Guid: cutil.GetPtr(virtualGUID)}}, corev1.SyncState_SYNCED)

		require.Len(t, ibifcs, 2)
		byPhysical := map[bool]cdbm.InfiniBandInterface{}
		for _, ibifc := range ibifcs {
			byPhysical[ibifc.IsPhysical] = ibifc
		}
		assert.Equal(t, recovered[0].ID, byPhysical[true].ID)
		assert.Equal(t, cutil.GetPtr(guid), byPhysical[true].GUID, "the physical function keeps its GUID")
		assert.Equal(t, cutil.GetPtr(virtualGUID), byPhysical[false].GUID)
		assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, byPhysical[false].Status)
	})

	t.Run("a reported Interface without a Partition ID is skipped", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		partition := newPartition(t, fx)
		missingPartition := physical(partition, 0)
		missingPartition.IbPartitionId = nil

		ibifcs := report(t, fx, []*corev1.InstanceIBInterfaceConfig{missingPartition}, bothGUIDs, corev1.SyncState_SYNCED)

		assert.Empty(t, ibifcs)
	})

	// The only reported Interface is recovered in the same pass that retires the row the Site
	// dropped. Neither may wait on the other, or both stay stuck on every later pass.
	t.Run("recovers a reported Interface and retires another the Site dropped", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		partition := newPartition(t, fx)
		remove := addInterface(t, fx, partition, 1, cdbm.InfiniBandInterfaceStatusDeleting)
		age(t, fx, remove)

		ibifcs := report(t, fx, []*corev1.InstanceIBInterfaceConfig{physical(partition, 0)}, bothGUIDs, corev1.SyncState_SYNCED)

		require.Len(t, ibifcs, 1)
		assert.NotEqual(t, remove.ID, ibifcs[0].ID)
		assert.Equal(t, 0, ibifcs[0].DeviceInstance)
		assert.Equal(t, cdbm.InfiniBandInterfaceStatusReady, ibifcs[0].Status)
	})

	t.Run("keeps a Deleting Interface the Site still reports", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		partition := newPartition(t, fx)
		retiring := addInterface(t, fx, partition, 0, cdbm.InfiniBandInterfaceStatusDeleting)
		age(t, fx, retiring)

		ibifcs := report(t, fx, []*corev1.InstanceIBInterfaceConfig{physical(partition, 0)}, bothGUIDs, corev1.SyncState_SYNCED)

		require.Len(t, ibifcs, 1, "the Deleting row must be kept and not revived or duplicated")
		assert.Equal(t, retiring.ID, ibifcs[0].ID)
		assert.Equal(t, cdbm.InfiniBandInterfaceStatusDeleting, ibifcs[0].Status)
	})

	t.Run("records a physical GUID the Site reports before the GUID", func(t *testing.T) {
		fx := newSpectrumXInventoryFixture(t)
		partition := newPartition(t, fx)
		ibifc := addInterface(t, fx, partition, 0, cdbm.InfiniBandInterfaceStatusPending)

		ibifcs := report(t, fx, []*corev1.InstanceIBInterfaceConfig{physical(partition, 0)},
			[]*corev1.InstanceIBInterfaceStatus{{PfGuid: cutil.GetPtr(guid)}}, corev1.SyncState_PENDING)

		require.Len(t, ibifcs, 1)
		assert.Equal(t, ibifc.ID, ibifcs[0].ID)
		assert.Equal(t, cutil.GetPtr(guid), ibifcs[0].PhysicalGUID)
		assert.Nil(t, ibifcs[0].GUID)
		assert.Equal(t, cdbm.InfiniBandInterfaceStatusPending, ibifcs[0].Status)
	})
}

func TestManageInstance_UpdateInstanceMetadata(t *testing.T) {
	fullConfig := &corev1.InstanceConfig{
		Tenant: &corev1.TenantConfig{
			TenantOrganizationId: "test-tenant-org-1",
			TenantKeysetIds:      []string{"keyset-1"},
			Hostname:             cutil.GetPtr("node-1.example.com"),
		},
		Os: &corev1.InstanceOperatingSystemConfig{
			PhoneHomeEnabled: true,
			Variant: &corev1.InstanceOperatingSystemConfig_Ipxe{
				Ipxe: &corev1.InlineIpxe{IpxeScript: "#!ipxe\nboot"},
			},
		},
		Network: &corev1.InstanceNetworkConfig{
			Interfaces: []*corev1.InstanceInterfaceConfig{{
				FunctionType:     corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
				NetworkSegmentId: &corev1.NetworkSegmentId{Value: uuid.NewString()},
			}},
		},
		Infiniband: &corev1.InstanceInfinibandConfig{
			IbInterfaces: []*corev1.InstanceIBInterfaceConfig{{
				Device:         "MT2910 Family [ConnectX-7]",
				DeviceInstance: 0,
				FunctionType:   corev1.InterfaceFunctionType_PHYSICAL_FUNCTION,
				IbPartitionId:  &corev1.IBPartitionId{Value: uuid.NewString()},
			}},
		},
		DpuExtensionServices: &corev1.InstanceDpuExtensionServicesConfig{
			ServiceConfigs: []*corev1.InstanceDpuExtensionServiceConfig{{
				ServiceId: uuid.NewString(),
				Version:   "V1-T1761856992374052",
			}},
		},
		Nvlink: &corev1.InstanceNVLinkConfig{
			GpuConfigs: []*corev1.InstanceNVLinkGpuConfig{{
				DeviceInstance:     0,
				LogicalPartitionId: &corev1.NVLinkLogicalPartitionId{Value: uuid.NewString()},
			}},
		},
		NetworkSecurityGroupId: cutil.GetPtr(uuid.NewString()),
		Spxconfig: &corev1.InstanceSpxConfig{
			SpxAttachments: []*corev1.InstanceSpxAttachment{{
				SpxPartitionId: &corev1.SpxPartitionId{Value: uuid.NewString()},
				Device:         testSpectrumXDevice,
				DeviceInstance: 0,
				AttachmentType: corev1.SpxAttachmentType_Physical,
			}},
		},
		PowerProfile: cutil.GetPtr("high-performance"),
	}

	promotedConfig := proto.Clone(fullConfig).(*corev1.InstanceConfig)
	promotedConfig.Network = &corev1.InstanceNetworkConfig{
		Interfaces: []*corev1.InstanceInterfaceConfig{
			fullConfig.Network.Interfaces[0],
			{
				FunctionType:      corev1.InterfaceFunctionType_VIRTUAL_FUNCTION,
				VirtualFunctionId: cutil.GetPtr(uint32(1)),
				NetworkSegmentId:  &corev1.NetworkSegmentId{Value: uuid.NewString()},
			},
		},
	}

	syncedNetworkStatus := &corev1.InstanceStatus{
		ConfigsSynced: corev1.SyncState_SYNCED,
		Network: &corev1.InstanceNetworkStatus{
			ConfigsSynced: corev1.SyncState_SYNCED,
		},
	}

	pendingNetworkStatus := &corev1.InstanceStatus{
		ConfigsSynced: corev1.SyncState_PENDING,
		Network: &corev1.InstanceNetworkStatus{
			ConfigsSynced: corev1.SyncState_PENDING,
		},
	}

	tests := []struct {
		name                   string
		dbDescription          *string
		dbLabels               map[string]string
		configVersion          string
		reportedConfig         *corev1.InstanceConfig
		reportedStatus         *corev1.InstanceStatus
		expectDeferred         bool
		followUpConfig         *corev1.InstanceConfig
		followUpStatus         *corev1.InstanceStatus
		expectedConfig         *corev1.InstanceConfig
		expectedIfVersionMatch *string
	}{
		{
			name:                   "preserves full reported InstanceConfig and sets IfVersionMatch",
			dbDescription:          cutil.GetPtr("updated-description"),
			dbLabels:               map[string]string{"env": "prod"},
			configVersion:          "V5-T1761856992374052",
			reportedConfig:         fullConfig,
			reportedStatus:         syncedNetworkStatus,
			expectedConfig:         fullConfig,
			expectedIfVersionMatch: cutil.GetPtr("V5-T1761856992374052"),
		},
		{
			name:           "omits IfVersionMatch and defaults nil Config when absent",
			expectedConfig: &corev1.InstanceConfig{},
		},
		{
			name:                   "defers staged network snapshot until Network reports SYNCED with promoted Interfaces",
			dbDescription:          cutil.GetPtr("updated-description"),
			dbLabels:               map[string]string{"env": "prod"},
			configVersion:          "V5-T1761856992374052",
			reportedConfig:         fullConfig,
			reportedStatus:         pendingNetworkStatus,
			expectDeferred:         true,
			followUpConfig:         promotedConfig,
			followUpStatus:         syncedNetworkStatus,
			expectedConfig:         promotedConfig,
			expectedIfVersionMatch: cutil.GetPtr("V5-T1761856992374052"),
		},
		{
			name:           "defers metadata sync when Network config is present without Network status",
			reportedConfig: fullConfig,
			expectDeferred: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			fx := newSpectrumXInventoryFixture(t)
			ctx := context.Background()

			if tt.dbDescription != nil || tt.dbLabels != nil {
				err := cdb.WithTx(ctx, fx.dbSession, func(tx *cdb.Tx) error {
					updated, updateErr := cdbm.NewInstanceDAO(fx.dbSession).Update(ctx, tx, cdbm.InstanceUpdateInput{
						InstanceID: fx.instance.ID,
						InstanceUpdateCommonInput: cdbm.InstanceUpdateCommonInput{
							Description: tt.dbDescription,
							Labels:      tt.dbLabels,
						},
					})
					if updateErr != nil {
						return updateErr
					}
					fx.instance = updated
					return nil
				})
				require.NoError(t, err)
			}

			controllerInstance := &corev1.Instance{
				Id:            &corev1.InstanceId{Value: fx.instance.ControllerInstanceID.String()},
				ConfigVersion: tt.configVersion,
				Config:        tt.reportedConfig,
				Status:        tt.reportedStatus,
				Metadata: &corev1.Metadata{
					Name:        "stale-site-name",
					Description: "stale-site-description",
					Labels: []*corev1.Label{
						{Key: "cloud-unsafe-op", Value: cutil.GetPtr("true")},
					},
				},
			}

			temporalClient := &tmocks.Client{}
			if tt.expectDeferred {
				err := fx.manager.UpdateInstanceMetadata(ctx, fx.site.ID, temporalClient, fx.instance.ID, controllerInstance)
				require.NoError(t, err)
				temporalClient.AssertNotCalled(t, "ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything, mock.Anything)
				if tt.followUpConfig == nil {
					return
				}
				controllerInstance.Config = tt.followUpConfig
				controllerInstance.Status = tt.followUpStatus
			}

			workflowRun := &tmocks.WorkflowRun{}
			workflowRun.On("GetID").Return("test-workflow-id")
			var capturedRequest *corev1.InstanceConfigUpdateRequest
			temporalClient.Mock.On(
				"ExecuteWorkflow",
				mock.Anything,
				client.StartWorkflowOptions{
					ID:        "site-instance-update-metadata-" + fx.instance.ID.String(),
					TaskQueue: queue.SiteTaskQueue,
				},
				"UpdateInstance",
				mock.Anything,
			).Run(func(args mock.Arguments) {
				var ok bool
				capturedRequest, ok = args.Get(3).(*corev1.InstanceConfigUpdateRequest)
				require.True(t, ok)
			}).Return(workflowRun, nil).Once()

			err := fx.manager.UpdateInstanceMetadata(ctx, fx.site.ID, temporalClient, fx.instance.ID, controllerInstance)
			require.NoError(t, err)
			require.NotNil(t, capturedRequest)

			assert.Equal(t, fx.instance.ControllerInstanceID.String(), capturedRequest.GetInstanceId().GetValue())
			assert.Equal(t, tt.expectedIfVersionMatch, capturedRequest.IfVersionMatch)
			assert.Equal(t, fx.instance.Name, capturedRequest.GetMetadata().GetName())

			expectedDescription := ""
			if tt.dbDescription != nil {
				expectedDescription = *tt.dbDescription
			}
			assert.Equal(t, expectedDescription, capturedRequest.GetMetadata().GetDescription())

			gotLabels := make(map[string]string, len(capturedRequest.GetMetadata().GetLabels()))
			for _, label := range capturedRequest.GetMetadata().GetLabels() {
				gotLabels[label.GetKey()] = label.GetValue()
			}
			expectedLabels := map[string]string{}
			for k, v := range tt.dbLabels {
				expectedLabels[k] = v
			}
			assert.Equal(t, expectedLabels, gotLabels)
			assert.True(t, proto.Equal(tt.expectedConfig, capturedRequest.GetConfig()), "expected InstanceConfig to be preserved intact")

			temporalClient.AssertExpectations(t)
			workflowRun.AssertExpectations(t)
		})
	}
}
