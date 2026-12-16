// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"
	"errors"
	"testing"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	cClient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
	"github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/util"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/protobuf/proto"
)

func TestManageExpectedMachineInventory_DiscoverExpectedMachineInventory(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	wid := "test-workflow-id"
	wrun := &tmocks.WorkflowRun{}
	wrun.On("GetID").Return(wid)

	type fields struct {
		siteID               uuid.UUID
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
		temporalPublishQueue string
		sitePageSize         int
		cloudPageSize        int
	}
	type args struct {
		// coreItems is how many Expected Machines Core returns.
		coreItems int
		// itemsWithoutID is how many of them Core returns without an ID.
		itemsWithoutID int
		// padBytesPerItem inflates every Expected Machine Core returns, so a published page can
		// outgrow the Temporal blob budget and force the publish page size down.
		padBytesPerItem int
		// linkedError fails GetAllExpectedMachinesLinked while GetAllExpectedMachines succeeds.
		linkedError error
		// wantPageItems is the Expected Machine count of each published page, in publish order.
		wantPageItems []int
	}
	tests := []struct {
		name   string
		fields fields
		args   args
	}{
		{
			name: "test collecting and publishing expected machine inventory, empty inventory",
			fields: fields{
				siteID:               uuid.New(),
				coreGrpcAtomicClient: coreGrpcAtomicClient,
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{
				coreItems:     0,
				wantPageItems: []int{0},
			},
		},
		{
			name: "test collecting and publishing expected machine inventory, normal inventory",
			fields: fields{
				siteID:               uuid.New(),
				coreGrpcAtomicClient: coreGrpcAtomicClient,
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{
				coreItems:     195,
				wantPageItems: []int{25, 25, 25, 25, 25, 25, 25, 20},
			},
		},
		{
			// The record is dropped from the items and from the ID list alike. If the two
			// counts differed, the last page would not report itself final and Cloud would skip
			// its deletion sweep.
			name: "test collecting and publishing expected machine inventory, record without ID",
			fields: fields{
				siteID:               uuid.New(),
				coreGrpcAtomicClient: coreGrpcAtomicClient,
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{
				coreItems:      30,
				itemsWithoutID: 1,
				wantPageItems:  []int{25, 4},
			},
		},
		{
			// At 115 KB an Expected Machine, 25 and 20 to a page both exceed the budget and 15 fits.
			name: "test collecting and publishing expected machine inventory, publish page steps down",
			fields: fields{
				siteID:               uuid.New(),
				coreGrpcAtomicClient: coreGrpcAtomicClient,
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{
				coreItems:       60,
				padBytesPerItem: 115 * 1024,
				wantPageItems:   []int{15, 15, 15, 15},
			},
		},
		{
			// These publishers start from 100 in production. At 21 KB an Expected Machine, 100 to
			// a page exceeds the Temporal limit, 95 exceeds the budget, and 90 fits.
			name: "test collecting and publishing expected machine inventory, publish page steps down from 100",
			fields: fields{
				siteID:               uuid.New(),
				coreGrpcAtomicClient: coreGrpcAtomicClient,
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        100,
			},
			args: args{
				coreItems:       200,
				padBytesPerItem: 21 * 1024,
				wantPageItems:   []int{90, 90, 20},
			},
		},
		{
			// A failed linked call fails the run before any page goes out, so no Expected Machine
			// is published without its linked record.
			name: "test collecting and publishing expected machine inventory, linked call fails",
			fields: fields{
				siteID:               uuid.New(),
				coreGrpcAtomicClient: coreGrpcAtomicClient,
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{
				coreItems:   60,
				linkedError: errors.New("failed to retrieve linked expected machines"),
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			tc := &tmocks.Client{}
			tc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
				mock.AnythingOfType("string"), mock.AnythingOfType("uuid.UUID"), mock.Anything).Return(wrun, nil)
			tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 0)

			manageInstance := NewManageExpectedMachineInventory(ManageInventoryConfig{
				SiteID:                tt.fields.siteID,
				CoreGrpcAtomicClient:  tt.fields.coreGrpcAtomicClient,
				TemporalPublishClient: tc,
				TemporalPublishQueue:  tt.fields.temporalPublishQueue,
				SitePageSize:          tt.fields.sitePageSize,
				CloudPageSize:         tt.fields.cloudPageSize,
			})

			ctx := context.Background()
			ctx = context.WithValue(ctx, cClient.MockWantCount, tt.args.coreItems)
			if tt.args.itemsWithoutID > 0 {
				ctx = context.WithValue(ctx, cClient.MockExpectedItemsWithoutID, tt.args.itemsWithoutID)
			}
			if tt.args.padBytesPerItem > 0 {
				ctx = context.WithValue(ctx, cClient.MockExpectedMachinePadBytes, tt.args.padBytesPerItem)
			}
			if tt.args.linkedError != nil {
				ctx = context.WithValue(ctx, cClient.MockExpectedMachinesLinkedError, tt.args.linkedError)
			}

			wantTotalItems := tt.args.coreItems - tt.args.itemsWithoutID

			err := manageInstance.DiscoverExpectedMachineInventory(ctx)
			assertItemIDsOnFinalPageOnly(t, tc.Calls, wantTotalItems)
			// The ID is derived from the item type and the Site. An empty or failed run sends one
			// status page under the unnumbered ID.
			assertPublishTargets(t, tc.Calls, "update-expectedmachine-inventory-"+tt.fields.siteID.String(),
				tt.fields.temporalPublishQueue, wantTotalItems == 0 || tt.args.linkedError != nil)
			if tt.args.linkedError != nil {
				require.ErrorIs(t, err, tt.args.linkedError)

				// Cloud gets one page carrying the failure and no inventory page.
				require.True(t, tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 1))
				inventory, ok := tc.Calls[0].Arguments[4].(*corev1.ExpectedMachineInventory)
				require.True(t, ok)
				assert.Equal(t, corev1.InventoryStatus_INVENTORY_STATUS_FAILED, inventory.InventoryStatus)
				assert.Nil(t, inventory.InventoryPage, "a failure carries no paging metadata")
				assert.Empty(t, inventory.ExpectedMachines)
				return
			}
			require.NoError(t, err)
			require.True(t, tc.AssertNumberOfCalls(t, "ExecuteWorkflow", len(tt.args.wantPageItems)))

			finalPages := []int{}
			for i, wantItems := range tt.args.wantPageItems {
				inventory, ok := tc.Calls[i].Arguments[4].(*corev1.ExpectedMachineInventory)
				require.True(t, ok)

				// The workflow name is the one Cloud registers.
				assert.Equal(t, "UpdateExpectedMachineInventory", tc.Calls[i].Arguments[2])

				assert.Equal(t, corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, inventory.InventoryStatus)
				assert.Len(t, inventory.ExpectedMachines, wantItems, "page %d Expected Machine count", i+1)
				assert.Equal(t, i+1, int(inventory.InventoryPage.CurrentPage))
				assert.Equal(t, wantTotalItems, int(inventory.InventoryPage.TotalItems))

				// A linked record travels on the page of its Expected Machine.
				itemMACs := []string{}
				for _, item := range inventory.ExpectedMachines {
					itemMACs = append(itemMACs, item.BmcMacAddress)
				}
				linkedMACs := []string{}
				for _, linked := range inventory.LinkedMachines {
					linkedMACs = append(linkedMACs, linked.BmcMacAddress)
				}
				assert.ElementsMatch(t, itemMACs, linkedMACs, "page %d linked records", i+1)

				if wantTotalItems == 0 {
					// Nothing to page through, so Cloud receives the configured page size and no
					// page total, which is how it recognizes an unpaged inventory.
					assert.Equal(t, tt.fields.cloudPageSize, int(inventory.InventoryPage.PageSize))
					assert.Equal(t, 0, int(inventory.InventoryPage.TotalPages))
					continue
				}

				assert.Equal(t, wantItems, int(inventory.InventoryPage.PageSize), "page %d reported size", i+1)
				// Temporal rejects workflow arguments over 2 MiB (limit.blobSize.error).
				payloads, payloadErr := util.NewTemporalDataConverter().ToPayloads(tt.fields.siteID, inventory)
				require.NoError(t, payloadErr)
				assert.LessOrEqual(t, proto.Size(payloads), 2*1024*1024, "page %d serialized size", i+1)
				if inventory.InventoryPage.CurrentPage == inventory.InventoryPage.TotalPages {
					finalPages = append(finalPages, i+1)
				}
			}

			if wantTotalItems > 0 {
				// Cloud runs its deletion sweep on the page where CurrentPage equals TotalPages,
				// so the last published page and only the last one has to satisfy it.
				assert.Equal(t, []int{len(tt.args.wantPageItems)}, finalPages)
			}
		})
	}
}

func TestManageExpectedMachine_CreateExpectedMachineOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.ExpectedMachine
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test create expected machine success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-machine-001"},
					BmcMacAddress:       "00:11:22:33:44:55",
					ChassisSerialNumber: "SN123456789",
				},
			},
			wantErr: false,
		},
		{
			name: "test create expected machine fail on missing MAC address",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-machine-002"},
					BmcMacAddress:       "",
					ChassisSerialNumber: "SN123456789",
				},
			},
			wantErr: true, // This should fail since MAC address is missing (now required)
		},
		{
			name: "test create expected machine fail on missing serial number",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-machine-003"},
					BmcMacAddress:       "00:11:22:33:44:55",
					ChassisSerialNumber: "",
				},
			},
			wantErr: true, // This should fail since serial number is missing (now required)
		},
		{
			name: "test create expected machine fail on missing id",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  nil,
					BmcMacAddress:       "00:11:22:33:44:55",
					ChassisSerialNumber: "SN123456789",
				},
			},
			wantErr: true,
		},
		{
			name: "test create expected machine fail on missing identifying information",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-machine-004"},
					BmcMacAddress:       "",
					ChassisSerialNumber: "",
				},
			},
			wantErr: true,
		},
		{
			name: "test create expected machine fail on missing request",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx:     context.Background(),
				request: nil,
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mm := NewManageExpectedMachine(tt.fields.coreGrpcAtomicClient)
			err := mm.CreateExpectedMachineOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageExpectedMachine_UpdateExpectedMachineOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.ExpectedMachine
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test update expected machine success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-update-001"},
					BmcMacAddress:       "00:11:22:33:44:55",
					ChassisSerialNumber: "SN123456789",
				},
			},
			wantErr: false,
		},
		{
			name: "test update expected machine fail on missing id",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  nil,
					BmcMacAddress:       "00:11:22:33:44:55",
					ChassisSerialNumber: "SN123456789",
				},
			},
			wantErr: true,
		},
		{
			name: "test update expected machine fail on missing MAC address",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-update-002"},
					BmcMacAddress:       "",
					ChassisSerialNumber: "SN123456789",
				},
			},
			wantErr: true, // This should fail since MAC address is missing (now required)
		},
		{
			name: "test update expected machine fail on missing serial number",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-update-003"},
					BmcMacAddress:       "00:11:22:33:44:55",
					ChassisSerialNumber: "",
				},
			},
			wantErr: true, // This should fail since serial number is missing (now required)
		},
		{
			name: "test update expected machine fail on missing both MAC and serial",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachine{
					Id:                  &corev1.UUID{Value: "test-update-004"},
					BmcMacAddress:       "",
					ChassisSerialNumber: "",
				},
			},
			wantErr: true, // This should fail since both MAC address and serial number are missing
		},
		{
			name: "test update expected machine fail on missing request",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx:     context.Background(),
				request: nil,
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mm := NewManageExpectedMachine(tt.fields.coreGrpcAtomicClient)
			err := mm.UpdateExpectedMachineOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageExpectedMachine_DeleteExpectedMachineOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.ExpectedMachineRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test delete expected machine success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachineRequest{
					Id:            &corev1.UUID{Value: "test-delete-001"},
					BmcMacAddress: "00:11:22:33:44:55",
				},
			},
			wantErr: false,
		},
		{
			name: "test delete expected machine fail on missing id",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachineRequest{
					Id:            nil,
					BmcMacAddress: "00:11:22:33:44:55",
				},
			},
			wantErr: true,
		},
		{
			name: "test delete expected machine success with missing BMC MAC address",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedMachineRequest{
					Id:            &corev1.UUID{Value: "test-delete-002"},
					BmcMacAddress: "",
				},
			},
			wantErr: false,
		},
		{
			name: "test delete expected machine fail on missing request",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx:     context.Background(),
				request: nil,
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mm := NewManageExpectedMachine(tt.fields.coreGrpcAtomicClient)
			err := mm.DeleteExpectedMachineOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageExpectedMachine_CreateExpectedMachinesOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.BatchExpectedMachineOperationRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test create expected machines success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.BatchExpectedMachineOperationRequest{
					ExpectedMachines: &corev1.ExpectedMachineList{
						ExpectedMachines: []*corev1.ExpectedMachine{
							{
								Id:                  &corev1.UUID{Value: "test-batch-001"},
								BmcMacAddress:       "00:11:22:33:44:55",
								ChassisSerialNumber: "SN123456789",
							},
							{
								Id:                  &corev1.UUID{Value: "test-batch-002"},
								BmcMacAddress:       "00:11:22:33:44:66",
								ChassisSerialNumber: "SN987654321",
							},
						},
					},
					AcceptPartialResults: true,
				},
			},
			wantErr: false,
		},
		{
			name: "test create expected machines fail on empty list",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.BatchExpectedMachineOperationRequest{
					ExpectedMachines: &corev1.ExpectedMachineList{
						ExpectedMachines: []*corev1.ExpectedMachine{},
					},
				},
			},
			wantErr: true,
		},
		{
			name: "test create expected machines fail on nil request",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx:     context.Background(),
				request: nil,
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mm := NewManageExpectedMachine(tt.fields.coreGrpcAtomicClient)
			response, err := mm.CreateExpectedMachinesOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
				assert.Nil(t, response)
			} else {
				assert.NoError(t, err)
				assert.NotNil(t, response)
				assert.Equal(t, len(tt.args.request.ExpectedMachines.ExpectedMachines), len(response.Results), "Should have result for each machine")

				// Verify that each result includes ID and MAC address via ExpectedMachine payload
				for i, result := range response.Results {
					assert.NotNil(t, result.GetExpectedMachine())
					assert.NotNil(t, result.GetExpectedMachine().GetId())
					assert.Equal(t, tt.args.request.ExpectedMachines.ExpectedMachines[i].GetId().GetValue(), result.GetExpectedMachine().GetId().GetValue(), "ID should be included in result")
					assert.Equal(t, tt.args.request.ExpectedMachines.ExpectedMachines[i].BmcMacAddress, result.GetExpectedMachine().GetBmcMacAddress(), "MAC address should be included in result")
				}
			}
		})
	}
}

func TestManageExpectedMachine_UpdateExpectedMachinesOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.BatchExpectedMachineOperationRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test update expected machines success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.BatchExpectedMachineOperationRequest{
					ExpectedMachines: &corev1.ExpectedMachineList{
						ExpectedMachines: []*corev1.ExpectedMachine{
							{
								Id:                  &corev1.UUID{Value: "test-batch-update-001"},
								BmcMacAddress:       "00:11:22:33:44:55",
								ChassisSerialNumber: "SN123456789",
							},
							{
								Id:                  &corev1.UUID{Value: "test-batch-update-002"},
								BmcMacAddress:       "00:11:22:33:44:66",
								ChassisSerialNumber: "SN987654321",
							},
						},
					},
					AcceptPartialResults: true,
				},
			},
			wantErr: false,
		},
		{
			name: "test update expected machines fail on empty list",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.BatchExpectedMachineOperationRequest{
					ExpectedMachines: &corev1.ExpectedMachineList{
						ExpectedMachines: []*corev1.ExpectedMachine{},
					},
				},
			},
			wantErr: true,
		},
		{
			name: "test update expected machines fail on nil request",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx:     context.Background(),
				request: nil,
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mm := NewManageExpectedMachine(tt.fields.coreGrpcAtomicClient)
			response, err := mm.UpdateExpectedMachinesOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
				assert.Nil(t, response)
			} else {
				assert.NoError(t, err)
				assert.NotNil(t, response)
				assert.Equal(t, len(tt.args.request.ExpectedMachines.ExpectedMachines), len(response.Results), "Should have result for each machine")

				// Verify that each result includes ID and MAC address via ExpectedMachine payload
				for i, result := range response.Results {
					assert.NotNil(t, result.GetExpectedMachine())
					assert.NotNil(t, result.GetExpectedMachine().GetId())
					assert.Equal(t, tt.args.request.ExpectedMachines.ExpectedMachines[i].GetId().GetValue(), result.GetExpectedMachine().GetId().GetValue(), "ID should be included in result")
					assert.Equal(t, tt.args.request.ExpectedMachines.ExpectedMachines[i].BmcMacAddress, result.GetExpectedMachine().GetBmcMacAddress(), "MAC address should be included in result")
				}
			}
		})
	}
}

func TestManageExpectedMachine_CreateExpectedMachineOnFlow(t *testing.T) {
	manager := NewManageExpectedMachine(nil)

	assert.NoError(t, manager.CreateExpectedMachineOnFlow(context.Background(), nil))
	assert.NoError(t, manager.CreateExpectedMachineOnFlow(context.Background(), &corev1.ExpectedMachine{}))
}

func TestManageExpectedMachine_CreateExpectedMachinesOnFlow(t *testing.T) {
	manager := NewManageExpectedMachine(nil)

	assert.NoError(t, manager.CreateExpectedMachinesOnFlow(context.Background(), nil))
	assert.NoError(t, manager.CreateExpectedMachinesOnFlow(context.Background(), &corev1.BatchExpectedMachineOperationRequest{}))
}
