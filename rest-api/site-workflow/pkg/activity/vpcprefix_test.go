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
	tmocks "go.temporal.io/sdk/mocks"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

func TestManageVpcPrefixInventory_DiscoverVpcPrefixInventory(t *testing.T) {
	tests := []struct {
		name          string
		count         int
		cloudPageSize int
		limit         uint32
		versionError  error
		legacy        bool
		wantFailure   string
	}{
		{name: "empty inventory", cloudPageSize: 25},
		{name: "normal inventory succeeds when Version is unavailable", count: 195, cloudPageSize: 25, limit: 100, versionError: status.Error(codes.Unavailable, "Version unavailable")},
		{name: "three prefixes fit one cloud page with a Core limit of two", count: 3, cloudPageSize: 3, limit: 2},
		{name: "configured zero limit reports unsuccessful collection", count: 1, cloudPageSize: 25, wantFailure: "too many VPC prefix IDs"},
		{name: "legacy inventory succeeds without a Core limit", count: 1, cloudPageSize: 25, legacy: true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			core := cClient.NewMockCoreGrpcClient()
			ctx := cClient.WithMockSitePrefixMaxFindByIDs(context.Background(), tt.limit)
			if tt.versionError != nil {
				ctx = cClient.WithMockSitePrefixVersionError(ctx, tt.versionError)
			}
			ctx = context.WithValue(ctx, cClient.MockWantCount, tt.count)
			ctx = context.WithValue(ctx, cClient.MockWantDeletedFilter, corev1.DeletedFilter_DELETED_FILTER_INCLUDE)
			if tt.legacy {
				ctx = context.WithValue(ctx, cClient.MockWantError, status.Error(codes.Unimplemented, "search unavailable"))
				core.GrpcServiceClient().(*cClient.MockCoreGrpcServiceClient).GetVpcPrefixesFunc = func(_ context.Context, req *corev1.VpcPrefixGetRequest) (*corev1.VpcPrefixList, error) {
					require.Empty(t, req.GetVpcPrefixIds())
					require.Equal(t, corev1.DeletedFilter_DELETED_FILTER_INCLUDE, req.GetDeleted())
					return &corev1.VpcPrefixList{VpcPrefixes: []*corev1.VpcPrefix{{Id: &corev1.VpcPrefixId{Value: uuid.NewString()}}}}, nil
				}
			}
			atomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
			atomicClient.SwapClient(core)
			tc := &tmocks.Client{}
			run := &tmocks.WorkflowRun{}
			run.On("GetID").Return("test-workflow-id")
			tc.On("ExecuteWorkflow", mock.Anything, mock.AnythingOfType("internal.StartWorkflowOptions"),
				mock.AnythingOfType("string"), mock.AnythingOfType("uuid.UUID"), mock.Anything).Return(run, nil)
			manager := NewManageVpcPrefixInventory(ManageInventoryConfig{
				SiteID: uuid.New(), CoreGrpcAtomicClient: atomicClient, TemporalPublishClient: tc,
				TemporalPublishQueue: "test-queue", SitePageSize: 100, CloudPageSize: tt.cloudPageSize,
			})
			err := manager.DiscoverVpcPrefixInventory(ctx)
			require.NotEmpty(t, tc.Calls)
			inventory := tc.Calls[0].Arguments.Get(4).(*corev1.VpcPrefixInventory)
			if tt.wantFailure != "" {
				require.ErrorContains(t, err, tt.wantFailure)
				require.Len(t, tc.Calls, 1)
				require.Equal(t, corev1.InventoryStatus_INVENTORY_STATUS_FAILED, inventory.GetInventoryStatus())
				require.Contains(t, inventory.GetStatusMsg(), tt.wantFailure)
				require.Nil(t, inventory.GetInventoryPage())
				return
			}
			require.NoError(t, err)
			totalPages := (tt.count + tt.cloudPageSize - 1) / tt.cloudPageSize
			tc.AssertNumberOfCalls(t, "ExecuteWorkflow", max(totalPages, 1))
			require.Len(t, inventory.GetVpcPrefixes(), min(tt.count, tt.cloudPageSize))
			require.Equal(t, corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, inventory.GetInventoryStatus())
			page := inventory.GetInventoryPage()
			require.EqualValues(t, totalPages, page.GetTotalPages())
			require.EqualValues(t, 1, page.GetCurrentPage())
			wantPageSize := tt.cloudPageSize
			if tt.count > 0 {
				wantPageSize = min(tt.count, tt.cloudPageSize)
			}
			require.EqualValues(t, wantPageSize, page.GetPageSize())
			require.EqualValues(t, tt.count, page.GetTotalItems())
			assertItemIDsOnFinalPageOnly(t, tc.Calls, tt.count)
		})
	}
}

func TestManageVpcPrefix_CreateVpcPrefixOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	name := "best_VpcPrefix_ever"
	prefix := "192.168.1.0/24"

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.VpcPrefixCreationRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test create VpcPrefix success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.VpcPrefixCreationRequest{
					Id:     &corev1.VpcPrefixId{Value: "b410867c-655a-11ef-bc4a-0393098e5d09"},
					Name:   name,
					Prefix: prefix,
					VpcId:  &corev1.VpcId{Value: uuid.NewString()},
				},
			},
			wantErr: false,
		},
		{
			name: "test create VpcPrefix fail on missing id",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.VpcPrefixCreationRequest{
					Id:     nil,
					Name:   name,
					Prefix: prefix,
					VpcId:  &corev1.VpcId{Value: uuid.NewString()},
				},
			},
			wantErr: true,
		},
		{
			name: "test create VpcPrefix fail on missing request",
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
			mm := NewManageVpcPrefix(tt.fields.coreGrpcAtomicClient)
			err := mm.CreateVpcPrefixOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageVpcPrefix_UpdateVpcPrefixOnSiteOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.VpcPrefixUpdateRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test update VpcPrefix success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.VpcPrefixUpdateRequest{
					Id: &corev1.VpcPrefixId{Value: "b410867c-655a-11ef-bc4a-0393098e5d09"},
				},
			},
			wantErr: false,
		},
		{
			name: "test update VpcPrefix fail on missing ID",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.VpcPrefixUpdateRequest{
					Id: nil,
				},
			},
			wantErr: true,
		},
		{
			name: "test update VpcPrefix fail on missing request",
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
			mm := NewManageVpcPrefix(tt.fields.coreGrpcAtomicClient)
			err := mm.UpdateVpcPrefixOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}

func TestManageVpcPrefix_DeleteVpcPrefixOnSiteOnSite(t *testing.T) {
	mockCoreGrpcClient := cClient.NewMockCoreGrpcClient()

	coreGrpcAtomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
	coreGrpcAtomicClient.SwapClient(mockCoreGrpcClient)

	type fields struct {
		coreGrpcAtomicClient *cClient.CoreGrpcAtomicClient
	}
	type args struct {
		ctx     context.Context
		request *corev1.VpcPrefixDeletionRequest
	}
	tests := []struct {
		name    string
		fields  fields
		args    args
		wantErr bool
	}{
		{
			name: "test delete VpcPrefix success",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.VpcPrefixDeletionRequest{
					Id: &corev1.VpcPrefixId{Value: "b410867c-655a-11ef-bc4a-0393098e5d09"},
				},
			},
			wantErr: false,
		},
		{
			name: "test delete VpcPrefix fail on blank ID",
			fields: fields{
				coreGrpcAtomicClient: coreGrpcAtomicClient,
			},
			args: args{
				ctx: context.Background(),
				request: &corev1.VpcPrefixDeletionRequest{
					Id: &corev1.VpcPrefixId{Value: ""},
				},
			},
			wantErr: true,
		},
		{
			name: "test delete VpcPrefix fail on missing request",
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
			mm := NewManageVpcPrefix(tt.fields.coreGrpcAtomicClient)
			err := mm.DeleteVpcPrefixOnSite(tt.args.ctx, tt.args.request)
			if tt.wantErr {
				assert.Error(t, err)
			} else {
				assert.NoError(t, err)
			}
		})
	}
}
