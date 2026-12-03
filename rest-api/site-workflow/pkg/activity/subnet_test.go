// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"

	"github.com/stretchr/testify/assert"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	cClient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
)

func TestManageSubnet_CreateSubnetOnSiteOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	subnetName := "the_best_subnet"
	vpcID := "9001"

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.NetworkSegmentCreationRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test create Subnet success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentCreationRequest{
					Name:  subnetName,
					VpcId: &corev1.VpcId{Value: vpcID},
					Prefixes: []*corev1.NetworkPrefix{
						&corev1.NetworkPrefix{
							Prefix: "10.0.0.1/8",
						},
					},
				},
			},
			wantErr: false,
		},
		{
			name: "test create Subnet, bad prefix, fail",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentCreationRequest{
					Name:  subnetName,
					VpcId: &corev1.VpcId{Value: vpcID},
					Prefixes: []*corev1.NetworkPrefix{
						&corev1.NetworkPrefix{
							Prefix: "abc123",
						},
					},
				},
			},
			wantErr: true,
		},
		{
			name: "test create Subnet, empty prefix list, fail",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentCreationRequest{
					Name:     subnetName,
					VpcId:    &corev1.VpcId{Value: vpcID},
					Prefixes: nil,
				},
			},
			wantErr: true,
		},
		{
			name: "test create Subnet, nil prefix in list, fail",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentCreationRequest{
					Name:  subnetName,
					VpcId: &corev1.VpcId{Value: vpcID},
					Prefixes: []*corev1.NetworkPrefix{
						nil,
						&corev1.NetworkPrefix{
							Prefix: "10.0.0.1/8",
						},
					},
				},
			},
			wantErr: true,
		},
		{
			name: "test create Subnet, no name, fail",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentCreationRequest{
					VpcId: &corev1.VpcId{Value: vpcID},
					Prefixes: []*corev1.NetworkPrefix{
						&corev1.NetworkPrefix{
							Prefix: "10.0.0.1/8",
						},
					},
				},
			},
			wantErr: true,
		},
		{
			name: "test create Subnet, no vpc ID, fail",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentCreationRequest{
					Name: subnetName,
					Prefixes: []*corev1.NetworkPrefix{
						&corev1.NetworkPrefix{
							Prefix: "10.0.0.1/8",
						},
					},
				},
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mm := NewManageSubnet(tt.fields.coreGrpcAtomicClient)
			err := mm.CreateSubnetOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageSubnet_DeleteSubnetOnSiteOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	subnetID := "555"

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.NetworkSegmentDeletionRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test delete Subnet success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentDeletionRequest{
					Id: &corev1.NetworkSegmentId{Value: subnetID},
				},
			},
			wantErr: false,
		},
		{
			name: "test delete Subnet, missing ID, fail",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentDeletionRequest{
					Id: nil,
				},
			},
			wantErr: true,
		},
		{
			name: "test delete Subnet, empty ID, fail",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.NetworkSegmentDeletionRequest{
					Id: &corev1.NetworkSegmentId{Value: ""},
				},
			},
			wantErr: true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			mm := NewManageSubnet(tt.fields.coreGrpcAtomicClient)
			err := mm.DeleteSubnetOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageSubnetInventory_DiscoverSubnetInventory(t *testing.T) {
	wid := "test-workflow-id"
	wrun := &tmocks.WorkflowRun{}
	wrun.On("GetID").Return(wid)

	type fields struct {
		siteID               uuid.UUID
		temporalPublishQueue string
		sitePageSize         int
		cloudPageSize        int
	}
	type args struct {
		wantTotalItems int
		coreIDLimit    uint32
	}
	tests := []struct {
		name   string
		fields fields
		args   args
	}{
		{
			name: "test collecting and publishing subnet inventory, empty inventory",
			fields: fields{
				siteID:               uuid.New(),
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{
				wantTotalItems: 0,
			},
		},
		{
			name: "test collecting and publishing subnet inventory, normal inventory",
			fields: fields{
				siteID:               uuid.New(),
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{
				wantTotalItems: 195,
			},
		},
		{
			// A rejected fetch must retry at Core's advertised size and still publish one complete Cloud page.
			name: "publishes complete inventory when Core limits requests to two IDs",
			fields: fields{
				siteID:               uuid.New(),
				temporalPublishQueue: "test-queue",
				sitePageSize:         100,
				cloudPageSize:        25,
			},
			args: args{wantTotalItems: 3, coreIDLimit: 2},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			tc := &tmocks.Client{}
			tc.Mock.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
				mock.AnythingOfType("string"), mock.AnythingOfType("uuid.UUID"), mock.Anything).Return(wrun, nil)
			tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 0)

			mockCore := cClient.NewMockCoreGrpcClient()
			core := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
			core.SwapClient(mockCore)
			var configRequests []bool
			var batchSizes []int
			if tt.args.coreIDLimit != 0 {
				service := mockCore.GrpcServiceClient().(*cClient.MockCoreGrpcServiceClient)
				service.OnVersionRequest = func(request *corev1.VersionRequest) {
					configRequests = append(configRequests, request.GetDisplayConfig())
				}
				service.OnFindNetworkSegmentsByIdsRequest = func(request *corev1.NetworkSegmentsByIdsRequest) {
					batchSizes = append(batchSizes, len(request.GetNetworkSegmentsIds()))
				}
			}
			manageSubnetInventory := NewManageSubnetInventory(ManageInventoryConfig{
				SiteID:                tt.fields.siteID,
				CoreGrpcAtomicClient:  core,
				TemporalPublishClient: tc,
				TemporalPublishQueue:  tt.fields.temporalPublishQueue,
				SitePageSize:          tt.fields.sitePageSize,
				CloudPageSize:         tt.fields.cloudPageSize,
			})

			ctx := context.Background()
			ctx = context.WithValue(ctx, cClient.MockWantCount, tt.args.wantTotalItems)
			if tt.args.coreIDLimit != 0 {
				ctx = context.WithValue(ctx, cClient.MockMaxFindByIDs, tt.args.coreIDLimit)
			}

			totalPages := tt.args.wantTotalItems / tt.fields.cloudPageSize
			if tt.args.wantTotalItems%tt.fields.cloudPageSize > 0 {
				totalPages++
			}

			err := manageSubnetInventory.DiscoverSubnetInventory(ctx)
			require.NoError(t, err)
			if tt.args.coreIDLimit != 0 {
				// Core rejects the first three IDs. Its advertised limit permits two
				// in the retry, leaving the last ID for the following request.
				assert.Equal(t, []bool{true}, configRequests)
				assert.Equal(t, []int{3, 2, 1}, batchSizes)
			}

			if tt.args.wantTotalItems == 0 {
				tc.AssertNumberOfCalls(t, "ExecuteWorkflow", 1)
			} else {
				tc.AssertNumberOfCalls(t, "ExecuteWorkflow", totalPages)
			}

			inventory, ok := tc.Calls[0].Arguments[4].(*corev1.SubnetInventory)
			assert.True(t, ok)

			firstPageItems := min(tt.fields.cloudPageSize, tt.args.wantTotalItems)
			assert.Len(t, inventory.Segments, firstPageItems)

			assert.Equal(t, corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, inventory.InventoryStatus)
			assert.Equal(t, totalPages, int(inventory.InventoryPage.TotalPages))
			assert.Equal(t, 1, int(inventory.InventoryPage.CurrentPage))
			// A status-only page reports the configured size. A populated page reports its item count.
			wantPageSize := firstPageItems
			if tt.args.wantTotalItems == 0 {
				wantPageSize = tt.fields.cloudPageSize
			}
			assert.Equal(t, wantPageSize, int(inventory.InventoryPage.PageSize))
			assert.Equal(t, tt.args.wantTotalItems, int(inventory.InventoryPage.TotalItems))
			assertItemIDsOnFinalPageOnly(t, tc.Calls, tt.args.wantTotalItems)

			// Cloud must receive each reported ID's segment exactly once across all published pages.
			var publishedIDs []string
			for _, call := range tc.Calls {
				page := call.Arguments[4].(*corev1.SubnetInventory)
				for _, segment := range page.GetSegments() {
					publishedIDs = append(publishedIDs, segment.GetId().GetValue())
				}
			}
			finalPage := tc.Calls[len(tc.Calls)-1].Arguments[4].(*corev1.SubnetInventory)
			assert.ElementsMatch(t, finalPage.GetInventoryPage().GetItemIds(), publishedIDs)
		})
	}
}
