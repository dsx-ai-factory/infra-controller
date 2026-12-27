// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package managers_test

import (
	"bytes"
	"encoding/json"
	"errors"
	"reflect"
	"runtime"
	"strings"
	"testing"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/expectedmachine"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/expectedpowershelf"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/expectedrack"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/components/managers/expectedswitch"
	"github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/datatypes/elektratypes"
	workflowtypes "github.com/NVIDIA/infra-controller/rest-api/site-agent/pkg/datatypes/managertypes/workflow"
	cClient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
	"github.com/google/uuid"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"go.temporal.io/sdk/mocks"
	"go.temporal.io/sdk/testsuite"
	"go.temporal.io/sdk/worker"
)

type subscriberWorker struct {
	worker.Worker
	activityNames []string
}

func (w *subscriberWorker) RegisterWorkflow(any) {}

func (w *subscriberWorker) RegisterActivity(fn any) {
	w.activityNames = append(w.activityNames, temporalFunctionName(fn))
}

func (w *subscriberWorker) legacyFlowActivityNames() []string {
	var names []string
	for _, name := range w.activityNames {
		if strings.HasSuffix(name, "OnFlow") {
			names = append(names, name)
		}
	}
	return names
}

func temporalFunctionName(fn any) string {
	// `RegisterActivity` exposes a method's short name to Temporal. The worker
	// interface has no registry lookup, so mirror that naming rule while we
	// record the real subscriber calls.
	fullName := runtime.FuncForPC(reflect.ValueOf(fn).Pointer()).Name()
	shortName := fullName[strings.LastIndex(fullName, ".")+1:]
	return strings.TrimSuffix(shortName, "-fm")
}

// In-flight pre-cutover executions can still schedule these activity names, so
// current site-agent workers must keep their no-op handlers registered.
func TestExpectedInventorySubscribersRegisterLegacyFlowActivities(t *testing.T) {
	tests := []struct {
		name     string
		register func(*elektratypes.Elektra) error
		expected []string
	}{
		{
			name: "expected machine",
			register: func(e *elektratypes.Elektra) error {
				return expectedmachine.NewExpectedMachineManager(e, nil, nil).RegisterSubscriber()
			},
			expected: []string{
				"CreateExpectedMachineOnFlow",
				"CreateExpectedMachinesOnFlow",
			},
		},
		{
			name: "expected switch",
			register: func(e *elektratypes.Elektra) error {
				return expectedswitch.NewExpectedSwitchManager(e, nil, nil).RegisterSubscriber()
			},
			expected: []string{"CreateExpectedSwitchOnFlow"},
		},
		{
			name: "expected power shelf",
			register: func(e *elektratypes.Elektra) error {
				return expectedpowershelf.NewExpectedPowerShelfManager(e, nil, nil).RegisterSubscriber()
			},
			expected: []string{"CreateExpectedPowerShelfOnFlow"},
		},
		{
			name: "expected rack",
			register: func(e *elektratypes.Elektra) error {
				return expectedrack.NewExpectedRackManager(e, nil, nil).RegisterSubscriber()
			},
			expected: []string{"CreateExpectedRackOnFlow"},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			temporalWorker := &subscriberWorker{}
			elektra := elektratypes.NewElektraTypes()
			elektra.Managers.Workflow.Temporal = workflowtypes.Temporal{Worker: temporalWorker}

			require.NoError(t, tc.register(elektra))
			require.ElementsMatch(t, tc.expected, temporalWorker.legacyFlowActivityNames())
		})
	}
}

func TestInventoryPublishers_RegisterPublisher(t *testing.T) {
	e := elektratypes.NewElektraTypes()
	e.Conf.Temporal.ClusterID = uuid.NewString()
	// Not 25 or 100, so a row that wants 40 proves its publisher reads the setting, and a row that
	// wants 25 or 100 proves it does not.
	e.Conf.Temporal.InventoryCloudPageSize = 40
	manager, err := managers.NewInstance(e)
	require.NoError(t, err)
	recorder := &inventoryWorker{}
	e.Managers.Workflow.Temporal.Worker = recorder
	e.Managers.CoreGrpc.Client = cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	e.Managers.CoreGrpc.Client.SwapClient(cClient.NewMockCoreGrpcClient())
	startErr := errors.New("Temporal unavailable")

	tests := []struct {
		name     string
		register func() error
		// activity names the activity to run when the publisher registers more than one. Empty
		// runs the last one registered.
		activity string
		// cloudWorkflow names the Cloud workflow that must receive a page reporting wantPageSize
		// when the registered activity runs on an empty Site.
		cloudWorkflow string
		wantPageSize  int32
	}{
		{name: "VPC", register: manager.API.VPC.RegisterPublisher, cloudWorkflow: "UpdateVpcInventory", wantPageSize: 40},
		{name: "VpcPrefix", register: manager.API.VpcPrefix.RegisterPublisher, cloudWorkflow: "UpdateVpcPrefixInventory", wantPageSize: 40},
		{name: "VpcPeering", register: manager.API.VpcPeering.RegisterPublisher, cloudWorkflow: "UpdateVpcPeeringInventory", wantPageSize: 40},
		{name: "Subnet", register: manager.API.Subnet.RegisterPublisher, cloudWorkflow: "UpdateSubnetInventory", wantPageSize: 40},
		{name: "InfiniBandPartition", register: manager.API.InfiniBandPartition.RegisterPublisher, cloudWorkflow: "UpdateInfiniBandPartitionInventory", wantPageSize: 40},
		{name: "SSHKeyGroup", register: manager.API.SSHKeyGroup.RegisterPublisher, cloudWorkflow: "UpdateSSHKeyGroupInventory", wantPageSize: 40},
		{name: "Instance", register: manager.API.Instance.RegisterPublisher, cloudWorkflow: "UpdateInstanceInventory", wantPageSize: 40},
		{name: "Tenant", register: manager.API.Tenant.RegisterPublisher, cloudWorkflow: "UpdateTenantInventory", wantPageSize: 40},
		{name: "InstanceType", register: manager.API.InstanceType.RegisterPublisher, cloudWorkflow: "UpdateInstanceTypeInventory", wantPageSize: 40},
		{name: "NetworkSecurityGroup", register: manager.API.NetworkSecurityGroup.RegisterPublisher, cloudWorkflow: "UpdateNetworkSecurityGroupInventory", wantPageSize: 40},
		// Expected Machine, Expected Power Shelf, and Expected Switch stay at 100 and do not read the configured page size.
		{name: "ExpectedMachine", register: manager.API.ExpectedMachine.RegisterPublisher, cloudWorkflow: "UpdateExpectedMachineInventory", wantPageSize: 100},
		{name: "ExpectedPowerShelf", register: manager.API.ExpectedPowerShelf.RegisterPublisher, cloudWorkflow: "UpdateExpectedPowerShelfInventory", wantPageSize: 100},
		// Expected Rack and Expected Rack Group stay at 25 and do not read the configured page size.
		{name: "ExpectedRack", register: manager.API.ExpectedRack.RegisterPublisher, cloudWorkflow: "UpdateExpectedRackInventory", wantPageSize: 25},
		{name: "ExpectedRackGroup", register: manager.API.ExpectedRackGroup.RegisterPublisher, cloudWorkflow: "UpdateExpectedRackGroupInventory", wantPageSize: 25},
		{name: "ExpectedSwitch", register: manager.API.ExpectedSwitch.RegisterPublisher, cloudWorkflow: "UpdateExpectedSwitchInventory", wantPageSize: 100},
		{name: "SKU", register: manager.API.SKU.RegisterPublisher, cloudWorkflow: "UpdateSkuInventory", wantPageSize: 40},
		{name: "DpuExtensionService", register: manager.API.DpuExtensionService.RegisterPublisher, cloudWorkflow: "UpdateDpuExtensionServiceInventory", wantPageSize: 40},
		{name: "NVLinkLogicalPartition", register: manager.API.NVLinkLogicalPartition.RegisterPublisher, cloudWorkflow: "UpdateNVLinkLogicalPartitionInventory", wantPageSize: 40},
		{name: "SpectrumXPartition", register: manager.API.SpectrumXPartition.RegisterPublisher, cloudWorkflow: "UpdateSpectrumXPartitionInventory", wantPageSize: 40},
		{name: "DhcpOptionSet", register: manager.API.DhcpOptionSet.RegisterPublisher, cloudWorkflow: "UpdateDhcpOptionSetInventory", wantPageSize: 40},
		// The Operating System manager registers three publishers, each built from its own configuration.
		{name: "OsImage", register: manager.API.OperatingSystem.RegisterPublisher, activity: "DiscoverOsImageInventory", cloudWorkflow: "UpdateOsImageInventory", wantPageSize: 40},
		{name: "OperatingSystem", register: manager.API.OperatingSystem.RegisterPublisher, activity: "DiscoverOperatingSystemInventory", cloudWorkflow: "UpdateOperatingSystemInventory", wantPageSize: 40},
		{name: "IpxeTemplate", register: manager.API.OperatingSystem.RegisterPublisher, activity: "DiscoverIpxeTemplateInventory", cloudWorkflow: "UpdateIpxeTemplateInventory", wantPageSize: 40},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var logs bytes.Buffer
			e.Log = zerolog.New(&logs).Level(zerolog.ErrorLevel)
			subscriber := mocks.NewClient(t)
			e.Managers.Workflow.Temporal.Subscriber = subscriber
			subscriber.On("ExecuteWorkflow", mock.Anything, mock.Anything, mock.Anything).Return(nil, startErr).Once()
			// One publisher per row, so a failed row leaves no expectation behind for the next one.
			publisher := &mocks.Client{}
			e.Managers.Workflow.Temporal.Publisher = publisher

			require.ErrorIs(t, tt.register(), startErr)
			var event struct {
				Error string `json:"error"`
			}
			require.NoError(t, json.Unmarshal(logs.Bytes(), &event), "expected a single error log")
			require.Equal(t, startErr.Error(), event.Error)

			publisher.On("ExecuteWorkflow", mock.Anything, mock.Anything, tt.cloudWorkflow, uuid.MustParse(e.Conf.Temporal.ClusterID),
				mock.MatchedBy(func(inventory interface{ GetInventoryPage() *corev1.InventoryPage }) bool {
					return inventory.GetInventoryPage().GetPageSize() == tt.wantPageSize
				})).Return(nil, nil).Once()
			var suite testsuite.WorkflowTestSuite
			env := suite.NewTestActivityEnvironment()
			activity := recorder.activity
			if tt.activity != "" {
				activity = recorder.activities[tt.activity]
				require.NotNil(t, activity, "%s is not registered", tt.activity)
			}
			env.RegisterActivity(activity)
			_, err := env.ExecuteActivity(activity)
			require.NoError(t, err)
			publisher.AssertExpectations(t)
		})
	}
}
