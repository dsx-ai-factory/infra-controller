// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"
	"testing"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	cClient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tClient "go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
)

func TestManageExpectedPowerShelfInventory_DiscoverExpectedPowerShelfInventory(t *testing.T) {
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
		// coreItems is how many Expected Power Shelves Core returns.
		coreItems int
		// itemsWithoutID is how many of them Core returns without an ID.
		itemsWithoutID int
		// wantPageItems is the Expected Power Shelf count of each published page, in publish order.
		wantPageItems []int
	}
	tests := []struct {
		name   string
		fields fields
		args   args
	}{
		{
			name: "test collecting and publishing expected power shelf inventory, empty inventory",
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
			name: "test collecting and publishing expected power shelf inventory, normal inventory",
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
			name: "test collecting and publishing expected power shelf inventory, record without ID",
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
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			tc := &tmocks.Client{}
			tc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
				mock.AnythingOfType("string"), mock.AnythingOfType("uuid.UUID"), mock.Anything).Return(wrun, nil)
			tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 0)

			manageInstance := NewManageExpectedPowerShelfInventory(ManageInventoryConfig{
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

			wantTotalItems := tt.args.coreItems - tt.args.itemsWithoutID

			err := manageInstance.DiscoverExpectedPowerShelfInventory(ctx)
			assertItemIDsOnFinalPageOnly(t, tc.Calls, wantTotalItems)
			require.NoError(t, err)
			require.True(t, tc.AssertNumberOfCalls(t, "ExecuteWorkflow", len(tt.args.wantPageItems)))

			finalPages := []int{}
			for i, wantItems := range tt.args.wantPageItems {
				inventory, ok := tc.Calls[i].Arguments[4].(*corev1.ExpectedPowerShelfInventory)
				require.True(t, ok)

				// The workflow name is the one Cloud registers, and the ID is derived from the item
				// type and the Site.
				assert.Equal(t, "UpdateExpectedPowerShelfInventory", tc.Calls[i].Arguments[2])
				options, ok := tc.Calls[i].Arguments[1].(tClient.StartWorkflowOptions)
				require.True(t, ok)
				assert.Contains(t, options.ID, "update-expectedpowershelf-inventory-"+tt.fields.siteID.String())

				assert.Equal(t, corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, inventory.InventoryStatus)
				assert.Len(t, inventory.ExpectedPowerShelves, wantItems, "page %d Expected Power Shelf count", i+1)
				assert.Equal(t, i+1, int(inventory.InventoryPage.CurrentPage))
				assert.Equal(t, wantTotalItems, int(inventory.InventoryPage.TotalItems))

				// A linked record travels on the page of its Expected Power Shelf.
				itemMACs := []string{}
				for _, item := range inventory.ExpectedPowerShelves {
					itemMACs = append(itemMACs, item.BmcMacAddress)
				}
				linkedMACs := []string{}
				for _, linked := range inventory.LinkedPowerShelves {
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

func TestManageExpectedPowerShelf_CreateExpectedPowerShelfOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.ExpectedPowerShelf
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test create expected power shelf success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-powershelf-001"},
					BmcMacAddress:        "00:11:22:33:44:55",
					ShelfSerialNumber:    "SHELF-123456789",
				},
			},
			wantErr: false,
		},
		{
			name: "test create expected power shelf fail on missing MAC address",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-powershelf-002"},
					BmcMacAddress:        "",
					ShelfSerialNumber:    "SHELF-123456789",
				},
			},
			wantErr: true,
		},
		{
			name: "test create expected power shelf fail on missing serial number",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-powershelf-003"},
					BmcMacAddress:        "00:11:22:33:44:55",
					ShelfSerialNumber:    "",
				},
			},
			wantErr: true,
		},
		{
			name: "test create expected power shelf fail on missing id",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: nil,
					BmcMacAddress:        "00:11:22:33:44:55",
					ShelfSerialNumber:    "SHELF-123456789",
				},
			},
			wantErr: true,
		},
		{
			name: "test create expected power shelf fail on missing identifying information",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-powershelf-004"},
					BmcMacAddress:        "",
					ShelfSerialNumber:    "",
				},
			},
			wantErr: true,
		},
		{
			name: "test create expected power shelf fail on missing request",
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
			mm := NewManageExpectedPowerShelf(tt.fields.coreGrpcAtomicClient)
			err := mm.CreateExpectedPowerShelfOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageExpectedPowerShelf_UpdateExpectedPowerShelfOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.ExpectedPowerShelf
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test update expected power shelf success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-update-001"},
					BmcMacAddress:        "00:11:22:33:44:55",
					ShelfSerialNumber:    "SHELF-123456789",
				},
			},
			wantErr: false,
		},
		{
			name: "test update expected power shelf fail on missing id",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: nil,
					BmcMacAddress:        "00:11:22:33:44:55",
					ShelfSerialNumber:    "SHELF-123456789",
				},
			},
			wantErr: true,
		},
		{
			name: "test update expected power shelf fail on missing MAC address",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-update-002"},
					BmcMacAddress:        "",
					ShelfSerialNumber:    "SHELF-123456789",
				},
			},
			wantErr: true,
		},
		{
			name: "test update expected power shelf fail on missing serial number",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-update-003"},
					BmcMacAddress:        "00:11:22:33:44:55",
					ShelfSerialNumber:    "",
				},
			},
			wantErr: true,
		},
		{
			name: "test update expected power shelf fail on missing both MAC and serial",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelf{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-update-004"},
					BmcMacAddress:        "",
					ShelfSerialNumber:    "",
				},
			},
			wantErr: true,
		},
		{
			name: "test update expected power shelf fail on missing request",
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
			mm := NewManageExpectedPowerShelf(tt.fields.coreGrpcAtomicClient)
			err := mm.UpdateExpectedPowerShelfOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageExpectedPowerShelf_DeleteExpectedPowerShelfOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.ExpectedPowerShelfRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test delete expected power shelf success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelfRequest{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-delete-001"},
					BmcMacAddress:        "00:11:22:33:44:55",
				},
			},
			wantErr: false,
		},
		{
			name: "test delete expected power shelf fail on missing id",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelfRequest{
					ExpectedPowerShelfId: nil,
					BmcMacAddress:        "00:11:22:33:44:55",
				},
			},
			wantErr: true,
		},
		{
			name: "test delete expected power shelf success with missing BMC MAC address",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.ExpectedPowerShelfRequest{
					ExpectedPowerShelfId: &corev1.UUID{Value: "test-delete-002"},
					BmcMacAddress:        "",
				},
			},
			wantErr: false,
		},
		{
			name: "test delete expected power shelf fail on missing request",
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
			mm := NewManageExpectedPowerShelf(tt.fields.coreGrpcAtomicClient)
			err := mm.DeleteExpectedPowerShelfOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageExpectedPowerShelf_CreateExpectedPowerShelfOnFlow(t *testing.T) {
	manager := NewManageExpectedPowerShelf(nil)

	assert.NoError(t, manager.CreateExpectedPowerShelfOnFlow(context.Background(), nil))
	assert.NoError(t, manager.CreateExpectedPowerShelfOnFlow(context.Background(), &corev1.ExpectedPowerShelf{}))
}
