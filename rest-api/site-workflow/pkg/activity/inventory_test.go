// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package activity

import (
	"context"
	"fmt"
	"slices"
	"testing"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	cClient "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/grpc/client"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tClient "go.temporal.io/sdk/client"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

// TestManageInventoryImpl_CollectAndPublishInventory proves that reducing a rejected
// Core batch preserves complete inventory and keeps Instance enrichment within Core's limit.
func TestManageInventoryImpl_CollectAndPublishInventory(t *testing.T) {
	tests := []struct {
		name          string
		postProcess   bool
		wantPageSizes []int
	}{
		{
			// Without enrichment, Cloud pages can remain larger than Core fetches.
			name:          "independent Cloud pages",
			wantPageSizes: []int{4, 3},
		},
		{
			// The real Instance postprocessor sends each page back to Core, which
			// enforces the same configured ID limit on propagation requests.
			name:          "Instance enrichment follows Core limit",
			postProcess:   true,
			wantPageSizes: []int{3, 3, 1},
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			grpcClient := cClient.NewMockCoreGrpcClient()
			serviceClient, ok := grpcClient.GrpcServiceClient().(*cClient.MockCoreGrpcServiceClient)
			require.True(t, ok)
			atomicClient := cClient.NewCoreGrpcAtomicClient(&cClient.CoreGrpcClientConfig{})
			atomicClient.SwapClient(grpcClient)
			logger := zerolog.Nop()
			// Unsorted UUIDs exercise the same selector format Core accepts while
			// making any reordering across fetch or enrichment pages visible.
			allIDValues := []string{
				"00000000-0000-4000-8000-000000000003",
				"00000000-0000-4000-8000-000000000001",
				"00000000-0000-4000-8000-000000000005",
				"00000000-0000-4000-8000-000000000002",
				"00000000-0000-4000-8000-000000000004",
				"00000000-0000-4000-8000-000000000007",
				"00000000-0000-4000-8000-000000000006",
			}
			allIDs := make([]*corev1.InstanceId, len(allIDValues))
			propagationStatuses := make([]*corev1.NetworkSecurityGroupPropagationObjectStatus, len(allIDValues))
			for i, id := range allIDValues {
				allIDs[i] = &corev1.InstanceId{Value: id}
				propagationStatuses[i] = &corev1.NetworkSecurityGroupPropagationObjectStatus{
					Id:     id,
					Status: corev1.NetworkSecurityGroupPropagationStatus_NSG_PROP_STATUS_FULL,
				}
			}
			wantCalls := []string{"fetch:7", "version", "fetch:3", "fetch:3", "fetch:1"}
			var calls []string
			// Check calls as they happen so an extra lookup or retry fails immediately.
			recordCall := func(call string) {
				require.Less(t, len(calls), len(wantCalls), "unexpected call: %s", call)
				require.Equal(t, wantCalls[len(calls)], call)
				calls = append(calls, call)
			}
			var requests [][]*corev1.InstanceId
			var published []*corev1.InstanceInventory
			propagationCalls := 0
			const coreLimit = 3
			// The context cap also constrains the real propagation RPC mock.
			ctx := cClient.WithMockSitePrefixMaxFindByIDs(context.Background(), coreLimit)
			serviceClient.VersionFunc = func(_ context.Context, request *corev1.VersionRequest) (*corev1.BuildInfo, error) {
				recordCall("version")
				require.True(t, request.GetDisplayConfig())
				return &corev1.BuildInfo{RuntimeConfig: &corev1.RuntimeConfig{MaxFindByIds: coreLimit}}, nil
			}
			serviceClient.GetNetworkSecurityGroupPropagationStatusFunc = func(_ context.Context, request *corev1.GetNetworkSecurityGroupPropagationStatusRequest) (*corev1.GetNetworkSecurityGroupPropagationStatusResponse, error) {
				require.True(t, tt.postProcess, "unexpected propagation request without enrichment")
				require.Less(t, propagationCalls, len(tt.wantPageSizes), "unexpected propagation request")
				start := propagationCalls * coreLimit
				end := min(start+coreLimit, len(allIDValues))
				require.Equal(t, allIDValues[start:end], request.GetInstanceIds())
				require.Empty(t, request.GetVpcIds(), "Instance enrichment must use InstanceIds only")
				propagationCalls++
				return &corev1.GetNetworkSecurityGroupPropagationStatusResponse{
					Instances: propagationStatuses[start:end],
				}, nil
			}
			impl := manageInventoryImpl[*corev1.InstanceId, *corev1.Instance, *corev1.InstanceInventory]{
				itemType: "Instance",
				config: ManageInventoryConfig{
					CoreGrpcAtomicClient: atomicClient,
					SitePageSize:         100,
					CloudPageSize:        4,
				},
				internalFindIDs: func(context.Context, *cClient.CoreGrpcClient) ([]*corev1.InstanceId, error) {
					return allIDs, nil
				},
				internalFindByIDs: func(_ context.Context, _ *cClient.CoreGrpcClient, ids []*corev1.InstanceId) ([]*corev1.Instance, error) {
					recordCall(fmt.Sprintf("fetch:%d", len(ids)))
					requests = append(requests, slices.Clone(ids))
					if len(ids) > coreLimit {
						return nil, status.Errorf(codes.InvalidArgument, "no more than %d IDs can be accepted", coreLimit)
					}
					instances := make([]*corev1.Instance, len(ids))
					for i, id := range ids {
						instances[i] = &corev1.Instance{Id: id}
					}
					return instances, nil
				},
				internalPagedInventory: instancePagedInventory,
				internalPublish: func(_ context.Context, _, _ string, page *corev1.InstanceInventory) error {
					require.Less(t, len(published), len(tt.wantPageSizes), "unexpected published page")
					published = append(published, page)
					return nil
				},
			}
			if tt.postProcess {
				impl.internalPagedInventoryPostProcess = instancePagedInventoryPostProcess
			}

			err := impl.CollectAndPublishInventory(ctx, &logger)
			require.NoError(t, err)
			assert.Equal(t, wantCalls, calls)
			// The rejected request consumes nothing. Later fetches retain the exact
			// advertised size without sorting, skipping, or duplicating any IDs.
			require.Equal(t, [][]*corev1.InstanceId{allIDs, allIDs[:3], allIDs[3:6], allIDs[6:]}, requests)
			require.Len(t, published, len(tt.wantPageSizes))
			var publishedIDs []*corev1.InstanceId
			for i, page := range published {
				assert.Equal(t, corev1.InventoryStatus_INVENTORY_STATUS_SUCCESS, page.GetInventoryStatus())
				assert.Len(t, page.GetInstances(), tt.wantPageSizes[i])
				assert.Equal(t, int32(tt.wantPageSizes[i]), page.GetInventoryPage().GetPageSize())
				assert.Equal(t, int32(len(allIDs)), page.GetInventoryPage().GetTotalItems())
				assert.Equal(t, int32(len(published)), page.GetInventoryPage().GetTotalPages())
				assert.Equal(t, int32(i+1), page.GetInventoryPage().GetCurrentPage())
				if tt.postProcess {
					// Each published page must contain the actual RPC response for
					// its instances, not just invoke the enrichment hook.
					start := i * coreLimit
					assert.Equal(t, propagationStatuses[start:start+tt.wantPageSizes[i]], page.GetNetworkSecurityGroupPropagations())
				} else {
					assert.Empty(t, page.GetNetworkSecurityGroupPropagations())
				}
				for _, instance := range page.GetInstances() {
					publishedIDs = append(publishedIDs, instance.GetId())
				}
				if i < len(published)-1 {
					assert.Empty(t, page.GetInventoryPage().GetItemIds())
				}
			}
			assert.Equal(t, allIDs, publishedIDs)
			assert.Equal(t, allIDValues, published[len(published)-1].GetInventoryPage().GetItemIds())
			if tt.postProcess {
				assert.Equal(t, len(tt.wantPageSizes), propagationCalls)
			} else {
				assert.Zero(t, propagationCalls)
			}
		})
	}
}

// TestInventoryCollector_fetchSitePage checks that retries make progress from the
// rejected batch and preserve the terminal fetch error when no smaller limit is usable.
func TestInventoryCollector_fetchSitePage(t *testing.T) {
	batchErr := status.Error(codes.InvalidArgument, "Core rejected the first batch")
	idErr := status.Error(codes.InvalidArgument, "Core rejected an ID in the reduced batch")
	unavailableErr := status.Error(codes.Unavailable, "Core unavailable")
	tests := []struct {
		name          string
		idCount       int
		sitePageSize  int
		runtimeConfig *corev1.RuntimeConfig
		versionErr    error
		fetchErrors   []error
		wantCalls     []string
		wantPageSize  int
	}{
		{
			// A response without RuntimeConfig cannot authorize a smaller retry.
			name:         "runtime config absent",
			idCount:      4,
			sitePageSize: 100,
			fetchErrors:  []error{batchErr},
			wantCalls:    []string{"fetch:4", "version"},
			wantPageSize: 100,
		},
		{
			// A reported zero cannot authorize a nonempty retry.
			name:          "zero limit",
			idCount:       4,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{},
			fetchErrors:   []error{batchErr},
			wantCalls:     []string{"fetch:4", "version"},
			wantPageSize:  100,
		},
		{
			// Compare with the actual batch, not the configured size of 100.
			name:          "limit equals partial batch",
			idCount:       4,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 4},
			fetchErrors:   []error{batchErr},
			wantCalls:     []string{"fetch:4", "version"},
			wantPageSize:  100,
		},
		{
			// More IDs remain than were sent, but a limit between those counts
			// must not increase the rejected batch or restart the cursor.
			name:          "limit exceeds batch but not remaining IDs",
			idCount:       7,
			sitePageSize:  4,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 5},
			fetchErrors:   []error{batchErr},
			wantCalls:     []string{"fetch:4", "version"},
			wantPageSize:  4,
		},
		{
			// A failed Version call cannot authorize even an otherwise useful
			// limit, and its error must not replace the fetch failure.
			name:          "Version fails with a usable limit",
			idCount:       4,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 2},
			versionErr:    unavailableErr,
			fetchErrors:   []error{batchErr},
			wantCalls:     []string{"fetch:4", "version"},
			wantPageSize:  100,
		},
		{
			// There is no smaller nonempty batch, so no config RPC is needed.
			name:          "single ID rejected",
			idCount:       1,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 1},
			fetchErrors:   []error{batchErr},
			wantCalls:     []string{"fetch:1"},
			wantPageSize:  100,
		},
		{
			// The response-size ladder also stops at one. An extra call fails the
			// test immediately instead of relying on a suite timeout to catch a loop.
			name:         "single response cannot shrink",
			idCount:      1,
			sitePageSize: 100,
			fetchErrors:  []error{status.Error(codes.ResourceExhausted, "response too large")},
			wantCalls:    []string{"fetch:1"},
			wantPageSize: 100,
		},
		{
			// The second failure is a different error. Return that error without
			// looping or substituting the first oversized-request rejection.
			name:          "reduced batch still invalid",
			idCount:       4,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 2},
			fetchErrors:   []error{batchErr, idErr},
			wantCalls:     []string{"fetch:4", "version", "fetch:2", "version"},
			wantPageSize:  2,
		},
		{
			// Config lookup cannot diagnose an unrelated status.
			name:          "unrelated fetch failure",
			idCount:       4,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 2},
			fetchErrors:   []error{unavailableErr},
			wantCalls:     []string{"fetch:4"},
			wantPageSize:  100,
		},
		{
			// One is a usable limit when the rejected request held multiple IDs.
			name:          "reduction to one succeeds",
			idCount:       4,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 1},
			fetchErrors:   []error{batchErr, nil},
			wantCalls:     []string{"fetch:4", "version", "fetch:1"},
			wantPageSize:  1,
		},
		{
			// A response can still exceed the byte limit after the ID limit is
			// satisfied. ResourceExhausted must step down from that reduced size.
			name:          "ID limit then response limit",
			idCount:       17,
			sitePageSize:  100,
			runtimeConfig: &corev1.RuntimeConfig{MaxFindByIds: 13},
			fetchErrors:   []error{batchErr, status.Error(codes.ResourceExhausted, "response too large"), nil},
			wantCalls:     []string{"fetch:17", "version", "fetch:13", "fetch:3"},
			wantPageSize:  3,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			grpcClient := cClient.NewMockCoreGrpcClient()
			serviceClient, ok := grpcClient.GrpcServiceClient().(*cClient.MockCoreGrpcServiceClient)
			require.True(t, ok)
			var calls []string
			// Check the order during callbacks so an unexpected retry cannot hang.
			recordCall := func(call string) {
				require.Less(t, len(calls), len(tt.wantCalls), "unexpected call: %s", call)
				require.Equal(t, tt.wantCalls[len(calls)], call)
				calls = append(calls, call)
			}
			serviceClient.VersionFunc = func(_ context.Context, request *corev1.VersionRequest) (*corev1.BuildInfo, error) {
				recordCall("version")
				require.True(t, request.GetDisplayConfig())
				return &corev1.BuildInfo{RuntimeConfig: tt.runtimeConfig}, tt.versionErr
			}
			ids := make([]int, tt.idCount)
			for i := range ids {
				ids[i] = tt.idCount - i
			}
			fetchCount := 0
			impl := manageInventoryImpl[int, int, *corev1.InstanceInventory]{
				config: ManageInventoryConfig{SitePageSize: tt.sitePageSize},
				internalFindByIDs: func(_ context.Context, _ *cClient.CoreGrpcClient, pageIDs []int) ([]int, error) {
					recordCall(fmt.Sprintf("fetch:%d", len(pageIDs)))
					require.Equal(t, ids[:len(pageIDs)], pageIDs, "retries must keep the same ID order and cursor")
					require.Less(t, fetchCount, len(tt.fetchErrors))
					fetchErr := tt.fetchErrors[fetchCount]
					fetchCount++
					if fetchErr != nil {
						return nil, fetchErr
					}
					return slices.Clone(pageIDs), nil
				},
			}
			collector := impl.newCollector(grpcClient)
			logger := zerolog.Nop()

			items, consumed, err := collector.fetchSitePage(context.Background(), &logger, ids)
			assert.Equal(t, tt.wantCalls, calls)
			assert.Equal(t, tt.wantPageSize, collector.sitePageSize)
			wantErr := tt.fetchErrors[len(tt.fetchErrors)-1]
			if wantErr != nil {
				assert.Same(t, wantErr, err)
				assert.Nil(t, items)
				assert.Zero(t, consumed)
				assert.Zero(t, collector.sitePagesFetched)
			} else {
				require.NoError(t, err)
				assert.Equal(t, ids[:tt.wantPageSize], items)
				assert.Equal(t, tt.wantPageSize, consumed)
				assert.Equal(t, 1, collector.sitePagesFetched)
			}
		})
	}
}

// pagedInventory is the paging accessor every inventory message generates, which lets one
// assertion cover a publish call whatever resource type it carries.
type pagedInventory interface {
	GetInventoryPage() *corev1.InventoryPage
}

// assertItemIDsOnFinalPageOnly checks the contract Cloud's deletion sweep rests on: the page
// reporting itself last carries every reported ID, and no other page carries any. Cloud reads
// the list only on that page, so sending it earlier repeats the whole Site once per page.
func assertItemIDsOnFinalPageOnly(t *testing.T, calls []mock.Call, wantTotalItems int) {
	t.Helper()
	for index, call := range calls {
		inventory, ok := call.Arguments[4].(pagedInventory)
		if !assert.True(t, ok, "publish call %d carries no inventory", index+1) {
			continue
		}
		// A failed collection reports no paging at all, so it has no list to place.
		page := inventory.GetInventoryPage()
		if page == nil {
			continue
		}
		// Cloud's own predicate, which counts a run with no pages of its own as complete.
		if page.GetTotalPages() == 0 || page.GetCurrentPage() == page.GetTotalPages() {
			assert.Len(t, page.GetItemIds(), wantTotalItems, "final page %d", index+1)
			continue
		}
		assert.Empty(t, page.GetItemIds(), "page %d of %d", page.GetCurrentPage(), page.GetTotalPages())
	}
}

// assertPublishTargets checks where each page was sent: the publish task queue, and a workflow
// ID numbered by page for inventory pages and left unnumbered for a status-only page.
func assertPublishTargets(t *testing.T, calls []mock.Call, workflowID, taskQueue string, statusOnly bool) {
	t.Helper()
	for index, call := range calls {
		options, ok := call.Arguments[1].(tClient.StartWorkflowOptions)
		if !assert.True(t, ok, "publish call %d carries no workflow options", index+1) {
			continue
		}
		wantID := fmt.Sprintf("%s-%d", workflowID, index+1)
		if statusOnly {
			wantID = workflowID
		}
		assert.Equal(t, wantID, options.ID, "page %d workflow ID", index+1)
		assert.Equal(t, taskQueue, options.TaskQueue, "page %d task queue", index+1)
	}
}

// assertItemIDsOnEveryPage is the contract for a resource that still carries the list
// everywhere, which SSH Key Group does until every Cloud worker requires a populated list
// before it sweeps.
func assertItemIDsOnEveryPage(t *testing.T, calls []mock.Call, wantTotalItems int) {
	t.Helper()
	for index, call := range calls {
		inventory, ok := call.Arguments[4].(pagedInventory)
		if !assert.True(t, ok, "publish call %d carries no inventory", index+1) {
			continue
		}
		page := inventory.GetInventoryPage()
		if page == nil {
			continue
		}
		assert.Len(t, page.GetItemIds(), wantTotalItems, "page %d", index+1)
	}
}
