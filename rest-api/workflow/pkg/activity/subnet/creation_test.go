// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package subnet

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	cwi "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/inventory"
	cwm "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/metrics"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"
	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	temporalEnums "go.temporal.io/api/enums/v1"
	"go.temporal.io/sdk/client"
	tmocks "go.temporal.io/sdk/mocks"
	"go.temporal.io/sdk/temporal"
	"go.temporal.io/sdk/testsuite"
	"go.temporal.io/sdk/workflow"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"
)

// expectSubnetCoreCall checks which subnet the activity asked about and supplies
// Core's reply. An RPC error leaves the activity with inventory alone.
func expectSubnetCoreCall(t *testing.T, siteClient *tmocks.Client, method string, want, reply proto.Message, rpcErr error) *mock.Call {
	t.Helper()
	var encoded []byte
	if rpcErr == nil {
		var err error
		encoded, err = protojson.Marshal(reply)
		require.NoError(t, err)
	}
	var bounded atomic.Bool
	run := &tmocks.WorkflowRun{}
	dispatch := siteClient.On("ExecuteWorkflow", mock.Anything, mock.MatchedBy(func(opts client.StartWorkflowOptions) bool {
		if opts.TaskQueue != queue.SiteTaskQueue || opts.WorkflowExecutionTimeout <= 0 {
			return false
		}
		fence, isFence := want.(*corev1.CancelNetworkSegmentCreationRequest)
		return !isFence || (opts.ID == "core-grpc-subnet-fence-"+fence.GetId().GetValue() && opts.WorkflowIDConflictPolicy == temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING)
	}), grpcproxy.Core.WorkflowName, mock.MatchedBy(func(request grpcproxy.Request) bool {
		received := want.ProtoReflect().Type().New().Interface()
		err := protojson.Unmarshal(request.RequestJSON, received)
		return err == nil && request.FullMethod == method && proto.Equal(received, want)
	})).Return(run, nil).Once()
	run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		_, hasDeadline := args.Get(0).(context.Context).Deadline()
		bounded.Store(hasDeadline)
		if rpcErr == nil {
			args.Get(1).(*grpcproxy.Response).ResponseJSON = encoded
		}
	}).Return(rpcErr).Once()
	t.Cleanup(func() {
		run.AssertExpectations(t)
		require.True(t, bounded.Load(), "inventory must bound the time it spends waiting for this subnet")
	})
	return dispatch
}

// TestCurrentClaimSegments checks the cloud page size and a smaller Core cap.
// A successful lookup establishes absence only for its own IDs when the next batch times out.
func TestCurrentClaimSegments(t *testing.T) {
	ids := make([]string, 26)
	for i := range ids {
		ids[i] = uuid.NewString()
	}
	slices.Sort(ids)
	request := func(values []string) *corev1.NetworkSegmentsByIdsRequest {
		result := &corev1.NetworkSegmentsByIdsRequest{}
		for _, id := range values {
			result.NetworkSegmentsIds = append(result.NetworkSegmentsIds, &corev1.NetworkSegmentId{Value: id})
		}
		return result
	}
	client := &tmocks.Client{}
	limit := swe.WrapErr(status.Error(codes.InvalidArgument, "no more than 13 IDs can be accepted"))
	// Put the highest ID first. A smaller Site cap must keep that claim in
	// the first batch even though the wire request itself is sorted.
	order := slices.Concat(ids[25:], ids[:25])
	firstIDs := slices.Concat(ids[:12], ids[25:])
	expectSubnetCoreCall(t, client, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, request(slices.Concat(ids[:24], ids[25:])), nil, limit)
	first := request(firstIDs)
	present := &corev1.NetworkSegment{Id: first.NetworkSegmentsIds[0]}
	expectSubnetCoreCall(t, client, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, first,
		&corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{present}}, nil)
	expectSubnetCoreCall(t, client, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, request(ids[12:25]), nil, context.DeadlineExceeded)
	ctx, cancel := context.WithTimeout(t.Context(), time.Second)
	found, err := currentClaimSegments(ctx, client, order)
	cancel()
	require.ErrorIs(t, err, context.DeadlineExceeded)
	require.Equal(t, firstIDs, slices.Sorted(maps.Keys(found)))
	require.True(t, proto.Equal(present, found[ids[0]]))
	for _, id := range firstIDs[1:] {
		require.Nil(t, found[id])
	}

	// A malformed success cannot establish either a conflicting owner or absence.
	for _, tc := range []struct {
		segments []*corev1.NetworkSegment
		message  string
	}{
		// The segment belongs to another batch.
		{[]*corev1.NetworkSegment{{Id: &corev1.NetworkSegmentId{Value: ids[2]}}}, "unexpected subnet ID"},
		// Two reports for one ID do not identify a unique current segment.
		{[]*corev1.NetworkSegment{present, present}, "duplicate subnet ID"},
	} {
		expectSubnetCoreCall(t, client, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, request(ids[:2]),
			&corev1.NetworkSegmentList{NetworkSegments: tc.segments}, nil)
		ctx, cancel := context.WithTimeout(t.Context(), time.Second)
		found, err := currentClaimSegments(ctx, client, ids[:2])
		cancel()
		require.ErrorContains(t, err, tc.message)
		require.Empty(t, found)
	}
}

// testManagedSubnetClaim follows the original REST request from a lost create
// reply through deletion. Each inventory pass reloads the subnet and its grant.
func testManagedSubnetClaim(t *testing.T) {
	ctx := context.Background()
	dbSession := testSubnetInitDB(t)
	defer dbSession.Close()
	util.TestSetupSchema(t, dbSession)
	storage := cipam.NewBunStorage(dbSession.DB, nil)
	require.NoError(t, storage.ApplyDbSchema())
	require.NoError(t, storage.DeleteAllPrefixes(ctx, ""))
	providerUser := testSubnetBuildUser(t, dbSession, uuid.NewString(), "provider", []string{"FORGE_PROVIDER_ADMIN"})
	provider := testSubnetSiteBuildInfrastructureProvider(t, dbSession, "provider", "provider", providerUser)
	creator := testSubnetBuildUser(t, dbSession, uuid.NewString(), "tenant", []string{"FORGE_TENANT_ADMIN"})
	tenant := testSubnetBuildTenant(t, dbSession, "tenant", "tenant", creator)
	site := testSubnetBuildSite(t, dbSession, provider, "site", providerUser)
	siteVpcID := uuid.New()
	vpc := testSubnetBuildVPC(t, dbSession, "vpc", provider, tenant, site, &siteVpcID, nil, creator)
	require.NotEqual(t, vpc.ID, siteVpcID, "Core must receive its own VPC ID")
	grantBlock := func(t *testing.T, name, prefix string) *cdbm.IPBlock {
		t.Helper()
		block := testSubnetBuildIPBlock(t, dbSession, name, site, provider, &tenant.ID,
			cdbm.IPBlockRoutingTypeDatacenterOnly, prefix, 24, cdbm.IPBlockProtocolVersionV4,
			false, cdbm.IPBlockStatusReady, creator)
		_, err := ipam.CreateIpamEntryForIPBlock(ctx, storage, block.Prefix, block.PrefixLength,
			block.RoutingType, provider.ID.String(), site.ID.String())
		require.NoError(t, err)
		_, err = ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, block, block.PrefixLength)
		require.NoError(t, err)
		return block
	}
	block := grantBlock(t, "tenant-block", "10.20.30.0")

	// The caller already owns the entire block when it loses the create reply.
	// Age the row beyond the interval that normally marks absent subnets missing.
	id := uuid.MustParse("defa0000-1234-4000-b000-000000000001")
	subnetDAO := cdbm.NewSubnetDAO(dbSession)
	claim := cdbm.SubnetCreateInput{
		SubnetID: &id, ControllerNetworkSegmentID: &id, Name: "compute", Description: cutil.GetPtr("caller description"),
		Org: tenant.Org, SiteID: site.ID, VpcID: vpc.ID, TenantID: tenant.ID, CreatedBy: creator.ID,
		RoutingType: &block.RoutingType, IPv4BlockID: &block.ID, IPv4Prefix: &block.Prefix,
		IPv4Gateway: cutil.GetPtr("10.20.30.1"), PrefixLength: block.PrefixLength,
		Status: cdbm.SubnetStatusPending, ClaimedVpcID: vpc.GetSiteID(),
	}
	saved, err := subnetDAO.Create(ctx, nil, claim)
	require.NoError(t, err)
	_, err = dbSession.DB.NewUpdate().Model(saved).Set("created = ?", time.Now().Add(-24*time.Hour)).WherePK().Exec(ctx)
	require.NoError(t, err)
	util.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.Subnet)(nil))

	siteClient := &tmocks.Client{}
	pool := testTemporalSiteClientPool(t)
	pool.IDClientMap[site.ID.String()] = siteClient
	t.Cleanup(func() { siteClient.AssertExpectations(t) })
	manager := NewManageSubnet(dbSession, pool, nil)
	blockDAO := cdbm.NewIPBlockDAO(dbSession)
	wantDescription := saved.Description
	assertOriginalClaim := func(t *testing.T, wantStatus string) {
		t.Helper()
		subnet, err := subnetDAO.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, wantStatus, subnet.Status)
		require.False(t, subnet.IsMissingOnSite)
		require.Equal(t, &siteVpcID, subnet.ClaimedVpcID)
		require.Equal(t, saved.ControllerNetworkSegmentID, subnet.ControllerNetworkSegmentID)
		require.Equal(t, saved.CreatedBy, subnet.CreatedBy)
		require.Equal(t, saved.TenantID, subnet.TenantID)
		require.Equal(t, saved.VpcID, subnet.VpcID)
		require.Equal(t, wantDescription, subnet.Description)
		require.Equal(t, saved.IPv4BlockID, subnet.IPv4BlockID)
		require.Equal(t, saved.IPv4Prefix, subnet.IPv4Prefix)
		require.Equal(t, saved.PrefixLength, subnet.PrefixLength)
		currentBlock, err := blockDAO.GetByID(ctx, nil, block.ID, nil)
		require.NoError(t, err)
		require.True(t, currentBlock.FullGrant)
	}

	// Absence in a complete inventory cannot settle a create whose reply was lost.
	empty := &corev1.SubnetInventory{}
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, empty)
	require.NoError(t, err)
	assertOriginalClaim(t, cdbm.SubnetStatusPending)

	current := saved.ToProto()
	current.Config.VpcId = &corev1.VpcId{Value: siteVpcID.String()}
	current.Config.SegmentType = corev1.NetworkSegmentType_TENANT
	current.Config.Mtu = cutil.GetPtr(int32(1500))
	current.Status = &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_READY}
	candidate := proto.CloneOf(current)
	candidate.Status.TenantState = corev1.TenantState_PROVISIONING
	inventory := &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{candidate}}
	find := &corev1.NetworkSegmentsByIdsRequest{NetworkSegmentsIds: []*corev1.NetworkSegmentId{current.Id}}
	different := proto.CloneOf(current)
	different.Config.Prefixes[0].Prefix = "10.20.31.0/24"
	admin := proto.CloneOf(current)
	admin.Config.SegmentType = corev1.NetworkSegmentType_ADMIN

	expectCurrent := func(segment *corev1.NetworkSegment) {
		t.Helper()
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find,
			&corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{segment}}, nil)
	}

	// Exercise the same single Temporal retry and lifecycle result as a real inventory workflow.
	runInventory := func(t *testing.T, page *corev1.SubnetInventory) []cwm.InventoryObjectLifecycleEvent {
		t.Helper()
		var suite testsuite.WorkflowTestSuite
		env := suite.NewTestWorkflowEnvironment()
		env.RegisterActivity(manager.UpdateSubnetsInDB)
		env.ExecuteWorkflow(func(wctx workflow.Context) ([]cwm.InventoryObjectLifecycleEvent, error) {
			wctx = workflow.WithActivityOptions(wctx, cwi.ActivityOptions())
			var events []cwm.InventoryObjectLifecycleEvent
			err := workflow.ExecuteActivity(wctx, manager.UpdateSubnetsInDB, site.ID, page).Get(wctx, &events)
			return events, err
		})
		require.NoError(t, env.GetWorkflowError())
		var events []cwm.InventoryObjectLifecycleEvent
		require.NoError(t, env.GetWorkflowResult(&events))
		return events
	}

	// Older inventory uses the cloud UUID as a name. A different segment using
	// that name cannot complete this REST creation or replace its controller ID.
	lookalike := proto.CloneOf(current)
	lookalike.Id = &corev1.NetworkSegmentId{Value: uuid.NewString()}
	lookalike.Metadata.Name = id.String()
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{lookalike}})
	require.NoError(t, err)
	assertOriginalClaim(t, cdbm.SubnetStatusPending)

	legacyID := uuid.New()
	legacy := testSubnetBuildSubnet(t, dbSession, "legacy", tenant, vpc, &legacyID, nil, nil, nil, nil, 24, cdbm.SubnetStatusProvisioning, creator)
	// A failed lookup cannot confirm the claim. The legacy update on the same page
	// must already be committed when the worker starts waiting for the Site.
	legacyReport := &corev1.NetworkSegment{Id: &corev1.NetworkSegmentId{Value: legacyID.String()}, Status: current.Status}
	var rowBeforeLookup *cdbm.Subnet
	var readErr error
	var lookupDeadline time.Time
	pageDeadline := time.Now().Add(10 * time.Second)
	pageCtx, cancelPage := context.WithDeadline(ctx, pageDeadline)
	defer cancelPage()
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, nil, context.DeadlineExceeded).
		Run(func(args mock.Arguments) {
			lookupDeadline, _ = args.Get(0).(context.Context).Deadline()
			rowBeforeLookup, readErr = subnetDAO.GetByID(ctx, nil, legacy.ID, nil)
		})
	_, err = manager.UpdateSubnetsInDB(pageCtx, site.ID, &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{candidate, legacyReport}})
	var partial *temporal.ApplicationError
	require.ErrorAs(t, err, &partial)
	require.Equal(t, PartialInventory, partial.Type())
	var partialEvents []cwm.InventoryObjectLifecycleEvent
	require.NoError(t, partial.Details(&partialEvents))
	require.Len(t, partialEvents, 1)
	require.Equal(t, legacy.ID, partialEvents[0].ObjectID)
	require.Equal(t, pageDeadline.Add(-5*time.Second), lookupDeadline, "the worker reserves time to persist the confirmed claims")
	require.NoError(t, readErr)
	require.NotNil(t, rowBeforeLookup)
	require.Equal(t, cdbm.SubnetStatusReady, rowBeforeLookup.Status)
	assertOriginalClaim(t, cdbm.SubnetStatusPending)

	for _, result := range []*corev1.NetworkSegmentList{
		// Even a successful lookup can omit the requested segment.
		{},
		// Core found this UUID but its current prefix belongs to another claim.
		{NetworkSegments: []*corev1.NetworkSegment{different}},
		// An Admin segment with the same UUID, VPC, and prefix cannot satisfy a tenant claim.
		{NetworkSegments: []*corev1.NetworkSegment{admin}},
	} {
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, result, nil)
		_, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
		require.NoError(t, err)
		assertOriginalClaim(t, cdbm.SubnetStatusPending)
	}

	// The same ID, VPC, and prefix prove identity. Readiness also requires a Site status.
	withoutStatus := proto.CloneOf(current)
	withoutStatus.Status = nil
	expectCurrent(withoutStatus)
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
	require.ErrorContains(t, err, "missing managed subnet status")
	assertOriginalClaim(t, cdbm.SubnetStatusPending)

	// A missing-on-Site result for the old Provisioning snapshot cannot overwrite that Ready row.
	markedMissing, err := manager.updateSubnetStatusInDB(ctx, legacy, cdbm.SubnetStatusError, "Subnet is missing on Site", cutil.GetPtr(true))
	require.NoError(t, err)
	require.False(t, markedMissing)
	actualLegacy, err := subnetDAO.GetByID(ctx, nil, legacy.ID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusReady, actualLegacy.Status)
	require.False(t, actualLegacy.IsMissingOnSite)

	// An earlier missing flag must clear when Core confirms the original segment.
	// Keep the same Pending snapshot for a second worker whose reply arrives later.
	pendingSnapshot, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, IsMissingOnSite: cutil.GetPtr(true)})
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusPending, pendingSnapshot.Status)
	require.True(t, pendingSnapshot.IsMissingOnSite)
	testClaimWriteRollbacks(t, dbSession, manager, pendingSnapshot, current)

	// A page with less than five seconds remaining cannot start a confirmation.
	shortCtx, cancelShort := context.WithTimeout(ctx, time.Second)
	_, err = manager.UpdateSubnetsInDB(shortCtx, site.ID, inventory)
	cancelShort()
	require.ErrorIs(t, err, context.DeadlineExceeded)
	retained, err := subnetDAO.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusPending, retained.Status)
	require.True(t, retained.IsMissingOnSite)
	require.Equal(t, pendingSnapshot.Updated, retained.Updated)

	configuring := proto.CloneOf(candidate)
	configuring.Status.TenantState = corev1.TenantState_CONFIGURING
	for _, tc := range []struct {
		name       string
		page       *corev1.SubnetInventory
		report     *corev1.NetworkSegment
		start      string
		wantStatus string
	}{
		// A metadata PATCH cannot discard the first exact Ready observation.
		{"listed claim becomes Ready", inventory, current, cdbm.SubnetStatusPending, cdbm.SubnetStatusReady},
		// An omitted Ready row can still exist on Core but no longer admit interfaces.
		{"omitted claim is configuring", empty, configuring, cdbm.SubnetStatusReady, cdbm.SubnetStatusProvisioning},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Status: &tc.start, IsMissingOnSite: cutil.GetPtr(false)})
			require.NoError(t, err)
			report := proto.CloneOf(tc.report)
			report.Config.Mtu = nil
			reply := &corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{report}}
			var patchErr error
			wantDescription = &tc.name
			expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, reply, nil).
				Run(func(mock.Arguments) {
					_, patchErr = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Description: wantDescription})
				})
			expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, reply, nil)
			events := runInventory(t, tc.page)
			require.NoError(t, patchErr)
			if tc.wantStatus == cdbm.SubnetStatusReady {
				require.Len(t, events, 1)
				require.Equal(t, id, events[0].ObjectID)
				require.NotNil(t, events[0].Created)
			} else {
				require.Empty(t, events)
			}
			assertOriginalClaim(t, tc.wantStatus)
		})
	}

	// Resume from the original Pending claim regardless of which race cases ran.
	wantDescription = pendingSnapshot.Description
	_, err = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{
		SubnetId: id, Status: &pendingSnapshot.Status, IsMissingOnSite: &pendingSnapshot.IsMissingOnSite, Description: wantDescription,
	})
	require.NoError(t, err)

	// A page can capitalize the UUID. Refresh its canonical ID and recover the original claim.
	// Replaying the same status and detail needs no Site call until inventory indicates another change.
	uppercase := proto.CloneOf(candidate)
	uppercase.Id.Value = strings.ToUpper(id.String())
	expectCurrent(candidate)
	events, err := manager.UpdateSubnetsInDB(ctx, site.ID, &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{uppercase}})
	require.NoError(t, err)
	require.Empty(t, events)
	assertOriginalClaim(t, cdbm.SubnetStatusProvisioning)
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
	require.NoError(t, err)

	ready := &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{current}}
	for _, tc := range []struct {
		created    time.Time
		wantStatus string
	}{
		{time.Now(), cdbm.SubnetStatusProvisioning},               // Still within the Site's creation grace interval.
		{time.Now().Add(-24 * time.Hour), cdbm.SubnetStatusError}, // An aged claim has the same absence evidence as an omitted row.
	} {
		_, err = dbSession.DB.NewUpdate().Model(saved).Set("created = ?", tc.created).WherePK().Exec(ctx)
		require.NoError(t, err)
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{}, nil)
		events, err = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
		require.NoError(t, err)
		require.Empty(t, events)
		provisioning, err := subnetDAO.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, tc.wantStatus, provisioning.Status)
		require.Equal(t, tc.wantStatus == cdbm.SubnetStatusError, provisioning.IsMissingOnSite)
		held, err := blockDAO.GetByID(ctx, nil, block.ID, nil)
		require.NoError(t, err)
		require.True(t, held.FullGrant)
	}
	for _, tc := range []struct {
		name       string
		start      string
		reply      *corev1.NetworkSegmentList
		wantStatus string
	}{
		// A Pending claim normally keeps its grant without recording absence.
		{"retry confirms a matching live segment", cdbm.SubnetStatusPending, &corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{current}}, cdbm.SubnetStatusReady},
		// A newly Provisioning claim also ignores absence during creation grace.
		{"retry confirms absence despite a matching Ready page", cdbm.SubnetStatusProvisioning, &corev1.NetworkSegmentList{}, cdbm.SubnetStatusError},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Another inventory admits this claim between the initial snapshot and
			// the exact absence reply. Only a fresh check can decide its admission.
			before, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Status: &tc.start, IsMissingOnSite: cutil.GetPtr(false)})
			require.NoError(t, err)
			_, err = dbSession.DB.NewUpdate().Model(saved).Set("created = ?", time.Now()).WherePK().Exec(ctx)
			require.NoError(t, err)
			t.Cleanup(func() {
				_, err := dbSession.DB.NewUpdate().Model(saved).Set("created = ?", before.Created).WherePK().Exec(ctx)
				require.NoError(t, err)
			})
			assertOriginalClaim(t, tc.start)
			var completed []cwm.InventoryObjectLifecycleEvent
			var completionErr error
			expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{}, nil).
				Run(func(mock.Arguments) {
					completed, completionErr = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
				})
			expectCurrent(current)
			// Run the same Ready page through the production activity retry policy.
			expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, tc.reply, nil)
			require.Empty(t, runInventory(t, ready))
			require.NoError(t, completionErr)
			require.Len(t, completed, 1)
			require.Equal(t, id, completed[0].ObjectID)
			require.NotNil(t, completed[0].Created)
			row, err := subnetDAO.GetByID(ctx, nil, id, nil)
			require.NoError(t, err)
			require.Equal(t, tc.wantStatus, row.Status)
			require.Equal(t, tc.wantStatus == cdbm.SubnetStatusError, row.IsMissingOnSite)
			held, err := blockDAO.GetByID(ctx, nil, block.ID, nil)
			require.NoError(t, err)
			require.True(t, held.FullGrant)
		})
	}
	t.Run("a later absence invalidates an outstanding Ready lookup", func(t *testing.T) {
		_, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Status: cutil.GetPtr(cdbm.SubnetStatusPending), IsMissingOnSite: cutil.GetPtr(false)})
		require.NoError(t, err)
		history := cdbm.NewStatusDetailDAO(dbSession)
		before, err := history.GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 1)
		require.NoError(t, err)
		// Core saw the segment before it disappeared. Apply the newer absence
		// first, then deliver that older Ready result to the waiting activity.
		var edited *cdbm.Subnet
		t.Cleanup(func() {
			_, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Name: &saved.Name})
			require.NoError(t, err)
		})
		var absenceErr, editErr, staleReadyErr error
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{current}}, nil).
			Run(func(mock.Arguments) {
				_, absenceErr = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
				if edited != nil {
					// Even a Ready lookup begun after the edit must recheck Core.
					_, staleReadyErr = manager.applyClaimReport(ctx, edited, current)
				}
			})
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{}, nil).
			Run(func(mock.Arguments) {
				edited, editErr = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Name: cutil.GetPtr("renamed during Site lookup")})
			})
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{}, nil)
		require.Empty(t, runInventory(t, ready))
		require.NoError(t, editErr)
		require.ErrorContains(t, staleReadyErr, "changed before inventory could record")
		require.NoError(t, absenceErr)
		assertOriginalClaim(t, cdbm.SubnetStatusPending)
		row, err := subnetDAO.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, "renamed during Site lookup", row.Name)
		after, err := history.GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 1)
		require.NoError(t, err)
		require.Equal(t, before, after)
	})
	// A later matching report restores the original provisioning claim.
	expectCurrent(candidate)
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
	require.NoError(t, err)
	assertOriginalClaim(t, cdbm.SubnetStatusProvisioning)
	expectCurrent(current)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
	require.NoError(t, err)
	require.Len(t, events, 1)
	require.Equal(t, id, events[0].ObjectID)
	require.NotNil(t, events[0].Created)
	assertOriginalClaim(t, cdbm.SubnetStatusReady)

	// Both workers observed Ready. The first writes a new MTU without changing
	// status. The older snapshot must not overwrite it with a different MTU.
	readySnapshot, err := subnetDAO.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)
	newer := proto.CloneOf(current)
	newer.Config.Mtu = cutil.GetPtr(int32(1480))
	readyAt, err := manager.applyClaimReport(ctx, readySnapshot, newer)
	require.NoError(t, err)
	require.Nil(t, readyAt)
	delayed := proto.CloneOf(current)
	delayed.Config.Mtu = cutil.GetPtr(int32(1440))
	readyAt, err = manager.applyClaimReport(ctx, readySnapshot, delayed)
	require.NoError(t, err)
	require.Nil(t, readyAt)
	completed, err := subnetDAO.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusReady, completed.Status)
	require.Equal(t, cutil.GetPtr(1480), completed.MTU)
	t.Run("omission lookup leaves unchanged admission alone", func(t *testing.T) {
		// Core confirms Ready and reports a different MTU. A missing page entry
		// calls for checking admission, so it must preserve the saved row and its revision.
		expectCurrent(delayed)
		events, err := manager.UpdateSubnetsInDB(ctx, site.ID, empty)
		require.NoError(t, err)
		require.Empty(t, events)
		row, err := subnetDAO.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, completed.MTU, row.MTU)
		require.Equal(t, completed.Updated, row.Updated)
	})
	readyDetails, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 2)
	require.NoError(t, err)
	require.Len(t, readyDetails, 2)
	require.ElementsMatch(t, []string{cdbm.SubnetStatusProvisioning, cdbm.SubnetStatusReady}, []string{readyDetails[0].Status, readyDetails[1].Status})
	for _, detail := range readyDetails {
		if detail.Status == cdbm.SubnetStatusReady {
			// The metric uses an inclusive cutoff, even if another status commits next.
			require.Equal(t, detail.Created, *events[0].Created)
		}
	}

	// The same newer Ready write must also win over an identity error observed
	// by a different inventory worker using the earlier snapshot.
	changed, err := manager.updateSubnetStatusInDB(ctx, readySnapshot, cdbm.SubnetStatusError, "stale identity conflict", nil)
	require.ErrorContains(t, err, `changed before inventory could record "stale identity conflict"`)
	require.False(t, changed)
	assertOriginalClaim(t, cdbm.SubnetStatusReady)

	// Releasing from a stale snapshot must check both the live status and the
	// exact prefix. Either error leaves this Ready subnet and its full grant intact.
	anotherPrefix := *completed
	anotherPrefix.IPv4Prefix = cutil.GetPtr("10.20.32.0")
	cloudVpc := *completed
	cloudVpc.ClaimedVpcID = &vpc.ID
	for _, tc := range []struct {
		stale         *cdbm.Subnet
		statusChanged bool
	}{
		{pendingSnapshot, true}, // The original Pending request is already Ready.
		{&anotherPrefix, false}, // The status matches but the saved prefix differs.
		{&cloudVpc, false},      // A cloud VPC ID cannot stand in for the original Site ID.
	} {
		released, err := ipam.ReleaseSubnetClaim(ctx, dbSession, tc.stale, tc.stale.Status)
		require.ErrorIs(t, err, cdbm.ErrSubnetCreationConflict)
		require.Equal(t, tc.statusChanged, errors.Is(err, ipam.ErrSubnetStatusChanged))
		require.False(t, released)
		assertOriginalClaim(t, cdbm.SubnetStatusReady)
	}

	// Replaying that same old page must check Core before changing Ready back to Provisioning.
	expectCurrent(current)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
	require.NoError(t, err)
	require.Empty(t, events)
	assertOriginalClaim(t, cdbm.SubnetStatusReady)

	// A failed lookup of a stale Provisioning page cannot establish absence.
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, nil, context.DeadlineExceeded)
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, inventory)
	require.ErrorIs(t, err, context.DeadlineExceeded)
	assertOriginalClaim(t, cdbm.SubnetStatusReady)

	// Once a subnet is Ready, even a fresh claim must close admission if Core confirms it is gone.
	_, err = dbSession.DB.NewUpdate().Model(saved).Set("created = ?", time.Now()).WherePK().Exec(ctx)
	require.NoError(t, err)
	for _, tc := range []struct {
		page        *corev1.SubnetInventory
		description string
		reappeared  bool
	}{
		{page: empty}, // A complete inventory can omit the removed segment.
		// A description-only PATCH wins while Core is answering a stale Provisioning page.
		{page: inventory, description: "updated while segment was absent"},
		// The same race must keep the subnet Ready if the retry finds it on Site.
		{page: inventory, description: "updated before segment returned", reappeared: true},
	} {
		if tc.description != "" {
			var patchErr error
			expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{}, nil).
				Run(func(mock.Arguments) {
					_, patchErr = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Description: &tc.description})
				})
			events, err = manager.UpdateSubnetsInDB(ctx, site.ID, tc.page)
			require.NoError(t, patchErr)
			require.ErrorContains(t, err, `changed before inventory could record "Subnet is missing on Site"`)
			require.Empty(t, events)
			wantDescription = &tc.description
			assertOriginalClaim(t, cdbm.SubnetStatusReady)
		}
		if tc.reappeared {
			expectCurrent(current)
			events, err = manager.UpdateSubnetsInDB(ctx, site.ID, tc.page)
			require.NoError(t, err)
			require.Empty(t, events)
			assertOriginalClaim(t, cdbm.SubnetStatusReady)
			continue
		}
		// The successful attempt uses its own exact lookup before closing admission.
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{}, nil)
		events, err = manager.UpdateSubnetsInDB(ctx, site.ID, tc.page)
		require.NoError(t, err)
		require.Empty(t, events)
		missing, err := subnetDAO.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		require.Equal(t, cdbm.SubnetStatusError, missing.Status)
		require.True(t, missing.IsMissingOnSite)
		require.Equal(t, wantDescription, missing.Description)
		require.Equal(t, saved.IPv4BlockID, missing.IPv4BlockID)
		require.Equal(t, saved.GetIPv4CIDR(), missing.GetIPv4CIDR())
		held, err := blockDAO.GetByID(ctx, nil, block.ID, nil)
		require.NoError(t, err)
		require.True(t, held.FullGrant)
		expectCurrent(current)
		_, err = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
		require.NoError(t, err)
		assertOriginalClaim(t, cdbm.SubnetStatusReady)
	}
	// The remaining cases exercise a claim whose creation grace period has elapsed.
	_, err = dbSession.DB.NewUpdate().Model(saved).Set("created = ?", completed.Created).WherePK().Exec(ctx)
	require.NoError(t, err)

	// An unchanged Ready report needs neither a Site call nor a second creation event.
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
	require.NoError(t, err)
	require.Empty(t, events)
	assertOriginalClaim(t, cdbm.SubnetStatusReady)

	// The UUID, status, and MTU can all match while the page names a foreign VPC.
	// Only a confirmed conflict from the fresh lookup may block interface admission.
	wrongVpc := proto.CloneOf(current)
	wrongVpc.Config.VpcId.Value = uuid.NewString()
	conflictingPage := &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{wrongVpc}}
	for _, inconclusive := range []*corev1.NetworkSegment{
		current,          // The page was stale; the exact lookup still matches.
		{Id: current.Id}, // The response provides no current ownership tuple.
	} {
		expectCurrent(inconclusive)
		events, err = manager.UpdateSubnetsInDB(ctx, site.ID, conflictingPage)
		require.NoError(t, err)
		require.Empty(t, events)
		assertOriginalClaim(t, cdbm.SubnetStatusReady)
	}
	// A metadata edit winning the comparison requires a fresh identity lookup,
	// just as a concurrent edit does for an absence report.
	var conflictPatchErr error
	wantDescription = cutil.GetPtr("edited during ownership check")
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find,
		&corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{different}}, nil).Run(func(mock.Arguments) {
		_, conflictPatchErr = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Description: wantDescription})
	})
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, conflictingPage)
	require.NoError(t, conflictPatchErr)
	require.ErrorContains(t, err, `changed before inventory could record "Site segment does not match the reserved subnet identity"`)
	require.Empty(t, events)
	assertOriginalClaim(t, cdbm.SubnetStatusReady)

	// On the retry Core confirms that the same UUID still has a different prefix.
	expectCurrent(different)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, conflictingPage)
	require.NoError(t, err)
	require.Empty(t, events)
	assertOriginalClaim(t, cdbm.SubnetStatusError)
	history, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 1)
	require.NoError(t, err)
	require.Len(t, history, 1)
	require.Equal(t, cdbm.SubnetStatusError, history[0].Status)
	require.Equal(t, cutil.GetPtr("Site segment does not match the reserved subnet identity"), history[0].Message)
	instance, err := cdbm.NewInstanceDAO(dbSession).Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "conflicting-subnet", TenantID: tenant.ID, InfrastructureProviderID: provider.ID, SiteID: site.ID,
		VpcID: vpc.ID, Status: cdbm.InstanceStatusReady, CreatedBy: creator.ID,
	})
	require.NoError(t, err)
	attach := cdbm.InterfaceCreateInput{
		InstanceID: instance.ID, SubnetID: &id, IsPhysical: true, Status: cdbm.InterfaceStatusPending, CreatedBy: creator.ID,
	}
	_, err = cdbm.NewInterfaceDAO(dbSession).Create(ctx, nil, attach)
	var unavailable *cdbm.SubnetNotReadyError
	require.ErrorAs(t, err, &unavailable)
	require.Equal(t, id, unavailable.SubnetID)

	// The same ownership tuple restores Ready, including older uppercase UUIDs.
	confirmed := proto.CloneOf(current)
	confirmed.Id.Value = strings.ToUpper(confirmed.Id.Value)
	confirmed.Config.VpcId.Value = strings.ToUpper(confirmed.Config.VpcId.Value)
	expectCurrent(confirmed)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
	require.NoError(t, err)
	require.Len(t, events, 1)
	assertOriginalClaim(t, cdbm.SubnetStatusReady)
	// The next identical page must skip a redundant lookup despite the UUID spelling.
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{confirmed}})
	require.NoError(t, err)
	require.Empty(t, events)

	// Even a current TERMINATED report can precede physical deletion. Ask Core
	// about this exact create before allowing an absence sweep to release its claim.
	terminated := proto.CloneOf(current)
	terminated.Status.TenantState = corev1.TenantState_TERMINATED
	terminalPage := &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{terminated}}
	cancel := &corev1.CancelNetworkSegmentCreationRequest{Id: current.Id, VpcId: current.Config.VpcId, Prefix: "10.20.30.0/24"}
	for _, outcome := range []struct {
		page   *corev1.SubnetInventory
		lookup *corev1.NetworkSegmentList
		reply  *corev1.CancelNetworkSegmentCreationResponse
		err    error
	}{
		// The segment has disappeared since a matching drain report. The fence times out.
		{page: terminalPage, lookup: &corev1.NetworkSegmentList{}, err: context.DeadlineExceeded},
		// The page omitted the ID but the fresh lookup sees the drain. A malformed
		// fence still supplies no authority to release the now-blocked claim.
		{page: empty, lookup: &corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{terminated}}, reply: &corev1.CancelNetworkSegmentCreationResponse{}},
	} {
		older, err := subnetDAO.GetByID(ctx, nil, id, nil)
		require.NoError(t, err)
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, outcome.lookup, nil)
		var attachErr error
		expectSubnetCoreCall(t, siteClient, corev1.Forge_CancelNetworkSegmentCreation_FullMethodName, cancel, outcome.reply, outcome.err).
			Run(func(mock.Arguments) {
				// Try the real interface insert while the fence is in flight.
				_, attachErr = cdbm.NewInterfaceDAO(dbSession).Create(ctx, nil, attach)
			})
		events, err = manager.UpdateSubnetsInDB(ctx, site.ID, outcome.page)
		require.Error(t, err)
		require.ErrorAs(t, attachErr, &unavailable)
		require.Equal(t, id, unavailable.SubnetID)
		require.Empty(t, events)
		// On the second pass the row was already Error when another worker read
		// it. Its delayed Ready observation must still lose to this drain.
		readyAt, err := manager.applyClaimReport(ctx, older, current)
		require.ErrorContains(t, err, `changed before inventory could record "Subnet is ready for use"`)
		require.Nil(t, readyAt)
		assertOriginalClaim(t, cdbm.SubnetStatusError)
	}
	// Repeated drain observations advance Updated without duplicating the detail.
	recent, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 2)
	require.NoError(t, err)
	require.Len(t, recent, 2)
	require.ElementsMatch(t, []string{cdbm.SubnetStatusReady, cdbm.SubnetStatusError}, []string{recent[0].Status, recent[1].Status})

	t.Run("equal worker clocks cannot reopen interface admission", func(t *testing.T) {
		synctest.Test(t, func(t *testing.T) {
			// The fake clock holds the same instant across real database transactions.
			// Capture an Error snapshot before the next drain and a metadata PATCH.
			before, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Description: wantDescription})
			require.NoError(t, err)
			drain, err := manager.recordClaimDrain(ctx, before, terminated, cdbm.SubnetStatusError, "")
			require.NoError(t, err)
			require.Equal(t, before.Updated.Add(time.Microsecond), drain.Updated)
			patched, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Name: cutil.GetPtr("renamed compute")})
			require.NoError(t, err)
			require.Equal(t, drain.Updated.Add(time.Microsecond), patched.Updated)
			cleared, err := subnetDAO.Clear(ctx, nil, cdbm.SubnetClearInput{SubnetId: id, Mtu: true})
			require.NoError(t, err)
			require.Equal(t, patched.Updated.Add(time.Microsecond), cleared.Updated)
			readyAt, err := manager.applyClaimReport(ctx, before, current)
			require.ErrorContains(t, err, `changed before inventory could record "Subnet is ready for use"`)
			require.Nil(t, readyAt)
			assertOriginalClaim(t, cdbm.SubnetStatusError)

			// An unclaimed subnet still reports the actual worker clock.
			unclaimed, err := subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: legacy.ID, Name: &legacy.Name})
			require.NoError(t, err)
			require.True(t, unclaimed.Updated.Equal(cdb.GetCurTime()))
		})
	})

	// A concurrent MTU update while the fence is in flight must survive the
	// confirmed drain even though Updated has advanced.
	var mtuErr error
	expectCurrent(terminated)
	expectSubnetCoreCall(t, siteClient, corev1.Forge_CancelNetworkSegmentCreation_FullMethodName, cancel,
		&corev1.CancelNetworkSegmentCreationResponse{Result: &corev1.CancelNetworkSegmentCreationResponse_CreatedSegment{CreatedSegment: terminated}}, nil).
		Run(func(mock.Arguments) {
			_, mtuErr = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: id, Mtu: cutil.GetPtr(1400)})
		})
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, terminalPage)
	require.NoError(t, err)
	require.NoError(t, mtuErr)
	require.Empty(t, events)
	assertOriginalClaim(t, cdbm.SubnetStatusDeleting)
	draining, err := subnetDAO.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)
	require.Equal(t, cutil.GetPtr(1400), draining.MTU)
	details, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 1)
	require.NoError(t, err)
	require.Len(t, details, 1)
	require.Equal(t, cdbm.SubnetStatusDeleting, details[0].Status)
	require.NotNil(t, details[0].Message)
	require.Contains(t, *details[0].Message, "IP prefix stays reserved")
	// A Ready page sent before deletion cannot admit new interfaces or replace
	// the saved deletion history, even if it arrives after the initial drain.
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, ready)
	require.NoError(t, err)
	require.Empty(t, events)
	assertOriginalClaim(t, cdbm.SubnetStatusDeleting)
	after, err := cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{id.String()}, 1)
	require.NoError(t, err)
	require.Equal(t, details, after)
	deleting, err := subnetDAO.GetByID(ctx, nil, id, nil)
	require.NoError(t, err)

	// A second subnet waiting for removal lets one exact lookup distinguish the
	// two claims even when the inventory page omits both.
	otherBlock := grantBlock(t, "other-block", "10.20.31.0")
	otherID := uuid.New()
	otherClaim := claim
	otherClaim.SubnetID = &otherID
	otherClaim.ControllerNetworkSegmentID = &otherID
	otherClaim.Name = "other"
	otherClaim.Status = cdbm.SubnetStatusDeleting
	otherClaim.IPv4BlockID = &otherBlock.ID
	otherClaim.IPv4Prefix = &otherBlock.Prefix
	otherClaim.IPv4Gateway = cutil.GetPtr("10.20.31.1")
	_, err = subnetDAO.Create(ctx, nil, otherClaim)
	require.NoError(t, err)
	// The Site sends the complete ID set on the last page. An earlier page cannot release either subnet.
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, &corev1.SubnetInventory{InventoryPage: &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2, TotalItems: 2}})
	require.NoError(t, err)
	assertOriginalClaim(t, cdbm.SubnetStatusDeleting)
	pair := &corev1.NetworkSegmentsByIdsRequest{NetworkSegmentsIds: []*corev1.NetworkSegmentId{current.Id, {Value: otherID.String()}}}
	slices.SortFunc(pair.NetworkSegmentsIds, func(a, b *corev1.NetworkSegmentId) int { return strings.Compare(a.Value, b.Value) })
	t.Run("a failed release preserves the partial lookup failure", func(t *testing.T) {
		// Either claim can be first. Reject its soft-delete after Core confirms
		// absence so both the database failure and the later timeout reach the caller.
		_, err := dbSession.DB.ExecContext(ctx, "ALTER TABLE subnet ADD CONSTRAINT reject_claim_delete CHECK (id NOT IN (?, ?) OR deleted IS NULL)", id, otherID)
		require.NoError(t, err)
		t.Cleanup(func() {
			_, err := dbSession.DB.ExecContext(ctx, "ALTER TABLE subnet DROP CONSTRAINT reject_claim_delete")
			require.NoError(t, err)
		})
		limit := swe.WrapErr(status.Error(codes.InvalidArgument, "no more than one ID can be accepted"))
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, pair, nil, limit)
		// Answer the two single-ID lookups in arrival order and verify their identities.
		var lookedUp []string
		run := &tmocks.WorkflowRun{}
		siteClient.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.Anything).
			Run(func(args mock.Arguments) {
				request := args.Get(3).(grpcproxy.Request)
				require.Equal(t, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, request.FullMethod)
				var find corev1.NetworkSegmentsByIdsRequest
				require.NoError(t, protojson.Unmarshal(request.RequestJSON, &find))
				require.Len(t, find.NetworkSegmentsIds, 1)
				lookedUp = append(lookedUp, find.NetworkSegmentsIds[0].GetValue())
			}).Return(run, nil).Twice()
		run.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
			args.Get(1).(*grpcproxy.Response).ResponseJSON = []byte("{}")
		}).Return(nil).Once()
		run.On("Get", mock.Anything, mock.Anything).Return(context.DeadlineExceeded).Once()

		events, err := manager.UpdateSubnetsInDB(ctx, site.ID, empty)
		require.ElementsMatch(t, []string{id.String(), otherID.String()}, lookedUp)
		require.ErrorIs(t, err, context.DeadlineExceeded)
		var failure *pgconn.PgError
		require.ErrorAs(t, err, &failure)
		require.Equal(t, "reject_claim_delete", failure.ConstraintName)
		require.Empty(t, events)
	})
	assertOriginalClaim(t, cdbm.SubnetStatusDeleting)
	other, err := subnetDAO.GetByID(ctx, nil, otherID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusDeleting, other.Status)
	otherBlock, err = blockDAO.GetByID(ctx, nil, otherBlock.ID, nil)
	require.NoError(t, err)
	require.True(t, otherBlock.FullGrant)

	// Only the second ID is gone. Core still lists the first while it drains.
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, pair,
		&corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{terminated}}, nil)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, empty)
	require.NoError(t, err)
	require.Len(t, events, 1)
	require.Equal(t, otherID, events[0].ObjectID)
	require.NotNil(t, events[0].Deleted)
	assertOriginalClaim(t, cdbm.SubnetStatusDeleting)
	_, err = subnetDAO.GetByID(ctx, nil, otherID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	otherBlock, err = blockDAO.GetByID(ctx, nil, otherBlock.ID, nil)
	require.NoError(t, err)
	require.False(t, otherBlock.FullGrant)

	// Core accepted and then deleted this exact segment before REST saw it Ready.
	// A matching drain report can establish which Pending creation to fence.
	_, err = ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, otherBlock, otherBlock.PrefixLength)
	require.NoError(t, err)
	drainedID := uuid.New()
	otherClaim.SubnetID, otherClaim.ControllerNetworkSegmentID = &drainedID, &drainedID
	otherClaim.Status = cdbm.SubnetStatusPending
	drained, err := subnetDAO.Create(ctx, nil, otherClaim)
	require.NoError(t, err)
	lastSeen := drained.ToProto()
	lastSeen.Config.VpcId = current.Config.VpcId
	lastSeen.Config.SegmentType = corev1.NetworkSegmentType_TENANT
	lastSeen.Status = terminated.Status
	drainedFind := &corev1.NetworkSegmentsByIdsRequest{NetworkSegmentsIds: []*corev1.NetworkSegmentId{lastSeen.Id}}
	drainedCancel := &corev1.CancelNetworkSegmentCreationRequest{Id: lastSeen.Id, VpcId: lastSeen.Config.VpcId, Prefix: *drained.GetIPv4CIDR()}
	// Replay the same Site page, including the UUID spelling an older agent can send.
	pageReport := proto.CloneOf(lastSeen)
	pageReport.Id.Value = strings.ToUpper(pageReport.Id.Value)
	pageReport.Config.VpcId.Value = strings.ToUpper(pageReport.Config.VpcId.Value)
	drainedPage := &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{pageReport}, InventoryPage: &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2}}
	cancelled := &corev1.CancelNetworkSegmentCreationResponse{Result: &corev1.CancelNetworkSegmentCreationResponse_Cancelled{Cancelled: &emptypb.Empty{}}}
	t.Run("failed cancellation detail leaves the claim Pending", func(t *testing.T) {
		// Reject the local detail after Core has retired the UUID. This rolls
		// back the attempted Deleting transition, so the same page must retry.
		_, err := dbSession.DB.ExecContext(ctx, "ALTER TABLE status_detail ADD CONSTRAINT reject_drain_confirmation CHECK (entity_id <> ? OR status <> ?)", drainedID.String(), cdbm.SubnetStatusDeleting)
		require.NoError(t, err)
		t.Cleanup(func() {
			_, err := dbSession.DB.ExecContext(ctx, "ALTER TABLE status_detail DROP CONSTRAINT reject_drain_confirmation")
			require.NoError(t, err)
		})
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, drainedFind, &corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{lastSeen}}, nil)
		expectSubnetCoreCall(t, siteClient, corev1.Forge_CancelNetworkSegmentCreation_FullMethodName, drainedCancel, cancelled, nil)
		events, err := manager.UpdateSubnetsInDB(ctx, site.ID, drainedPage)
		var failure *pgconn.PgError
		require.ErrorAs(t, err, &failure)
		require.Equal(t, "reject_drain_confirmation", failure.ConstraintName)
		require.Empty(t, events)
		retained, err := subnetDAO.GetByID(ctx, nil, drainedID, nil)
		require.NoError(t, err)
		require.Equal(t, cdbm.SubnetStatusPending, retained.Status)
	})
	// A different VPC's stale draining report cannot authorize a fence when
	// the fresh lookup is empty.
	foreign := proto.CloneOf(drainedPage)
	foreign.Segments[0].Config.VpcId.Value = uuid.NewString()
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, drainedFind, &corev1.NetworkSegmentList{}, nil)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, foreign)
	require.NoError(t, err)
	require.Empty(t, events)
	drained, err = subnetDAO.GetByID(ctx, nil, drainedID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusPending, drained.Status)
	require.False(t, drained.IsMissingOnSite)

	// Another allocation holds this block's real grant lock while Core confirms removal.
	lockCtx, cancelLock := context.WithTimeout(ctx, 8*time.Second)
	defer cancelLock()
	grantTx, err := cdb.BeginTx(lockCtx, dbSession, nil)
	require.NoError(t, err)
	lockID := cdb.GetAdvisoryLockIDFromString(tenant.ID.String() + "-" + otherBlock.ID.String())
	require.NoError(t, grantTx.AcquireAdvisoryLock(lockCtx, lockID, false))
	// The segment has disappeared since that page. Replaying its exact fence,
	// independently of the empty lookup, confirms that release is authorized.
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, drainedFind, &corev1.NetworkSegmentList{}, nil)
	expectSubnetCoreCall(t, siteClient, corev1.Forge_CancelNetworkSegmentCreation_FullMethodName, drainedCancel, cancelled, nil)
	events, err = manager.UpdateSubnetsInDB(lockCtx, site.ID, drainedPage)
	require.ErrorIs(t, err, cdb.ErrXactAdvisoryLockFailed)
	require.Empty(t, events)
	require.NoError(t, grantTx.Rollback())
	drained, err = subnetDAO.GetByID(ctx, nil, drainedID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusDeleting, drained.Status)
	require.False(t, drained.IsMissingOnSite)
	details, err = cdbm.NewStatusDetailDAO(dbSession).GetRecentByEntityIDs(ctx, nil, []string{drainedID.String()}, 1)
	require.NoError(t, err)
	require.Len(t, details, 1)
	require.Equal(t, cdbm.SubnetStatusDeleting, details[0].Status)
	require.Equal(t, cutil.GetPtr("The Site confirmed removal of this Subnet. Its IP prefix is awaiting release"), details[0].Message)
	otherBlock, err = blockDAO.GetByID(ctx, nil, otherBlock.ID, nil)
	require.NoError(t, err)
	require.True(t, otherBlock.FullGrant)

	// Only the original draining segment remains in this complete inventory.
	// The saved Deleting decision allows a fresh exact lookup to finish release.
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, drainedFind, &corev1.NetworkSegmentList{}, nil)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, &corev1.SubnetInventory{
		InventoryPage: &corev1.InventoryPage{CurrentPage: 1, TotalPages: 1, TotalItems: 1, ItemIds: []string{id.String()}},
	})
	require.NoError(t, err)
	require.Len(t, events, 1)
	require.Equal(t, drainedID, events[0].ObjectID)
	require.NotNil(t, events[0].Deleted)
	_, err = subnetDAO.GetByID(ctx, nil, drainedID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	otherBlock, err = blockDAO.GetByID(ctx, nil, otherBlock.ID, nil)
	require.NoError(t, err)
	reissued, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, otherBlock, otherBlock.PrefixLength)
	require.NoError(t, err)
	require.Equal(t, drainedCancel.Prefix, reissued.Cidr)

	// A later inventory confirms removal of the original draining segment as well.
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, find, &corev1.NetworkSegmentList{}, nil)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, empty)
	require.NoError(t, err)
	require.Len(t, events, 1)
	require.Equal(t, id, events[0].ObjectID)
	require.NotNil(t, events[0].Deleted)
	_, err = subnetDAO.GetByID(ctx, nil, id, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	currentBlock, err := blockDAO.GetByID(ctx, nil, block.ID, nil)
	require.NoError(t, err)
	require.False(t, currentBlock.FullGrant)

	// Replay old positive inventory after the normal undelete grace period and
	// while the prefix is free. A Site import could otherwise take the block back.
	util.TestInventoryAgeDeletedTimestamp(ctx, t, dbSession, (*cdbm.Subnet)(nil), id)
	util.TestInventoryAgeUpdatedTimestamp(ctx, t, dbSession, (*cdbm.Subnet)(nil), (*cdbm.IPBlock)(nil))
	// Use the parent UUID recognized by the Site-import path, so a missing
	// parent cannot accidentally prevent an otherwise valid restore.
	restore := proto.CloneOf(candidate)
	restore.Config.VpcId.Value = vpc.ID.String()
	_, err = manager.UpdateSubnetsInDB(ctx, site.ID, &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{restore}})
	require.NoError(t, err)
	_, err = subnetDAO.GetByID(ctx, nil, id, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	currentBlock, err = blockDAO.GetByID(ctx, nil, block.ID, nil)
	require.NoError(t, err)
	require.False(t, currentBlock.FullGrant)

	// Another subnet takes the same block before a second worker finishes
	// processing the old cancellation. Its grant must survive that replay.
	grant, err := ipam.CreateChildIpamEntryForIPBlock(ctx, nil, dbSession, storage, currentBlock, currentBlock.PrefixLength)
	require.NoError(t, err)
	require.Equal(t, cancel.Prefix, grant.Cidr)
	replacementID := uuid.New()
	claim.SubnetID = &replacementID
	claim.ControllerNetworkSegmentID = &replacementID
	claim.Name = "replacement"
	_, err = subnetDAO.Create(ctx, nil, claim)
	require.NoError(t, err)
	released, err := ipam.ReleaseSubnetClaim(ctx, dbSession, deleting, cdbm.SubnetStatusDeleting)
	require.NoError(t, err)
	require.False(t, released)
	replacement, err := subnetDAO.GetByID(ctx, nil, replacementID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusPending, replacement.Status)
	require.Equal(t, &grant.Cidr, replacement.GetIPv4CIDR())
	require.Equal(t, &block.ID, replacement.IPv4BlockID)
	currentBlock, err = blockDAO.GetByID(ctx, nil, block.ID, nil)
	require.NoError(t, err)
	require.True(t, currentBlock.FullGrant)
	// Once the replacement is Ready, an instance can race its final prefix release.
	replacement, err = subnetDAO.Update(ctx, nil, cdbm.SubnetUpdateInput{SubnetId: replacement.ID, Status: cutil.GetPtr(cdbm.SubnetStatusReady)})
	require.NoError(t, err)
	// The page predates the replacement. Its current Site record confirms it can still accept interfaces.
	observed := proto.CloneOf(current)
	observed.Id.Value = replacementID.String()
	observedRequest := &corev1.NetworkSegmentsByIdsRequest{NetworkSegmentsIds: []*corev1.NetworkSegmentId{observed.Id}}
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, observedRequest,
		&corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{observed}}, nil)
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, empty)
	require.NoError(t, err)
	require.Empty(t, events)
	replacement, err = subnetDAO.GetByID(ctx, nil, replacement.ID, nil)
	require.NoError(t, err)
	require.Equal(t, cdbm.SubnetStatusReady, replacement.Status)
	require.False(t, replacement.IsMissingOnSite)
	// Two overlapping inventories read the Ready claim before it is released.
	// One late lookup reports a live MTU update, the other reports exact absence.
	observed.Config.Mtu = cutil.GetPtr(int32(1440))
	observedPage := &corev1.SubnetInventory{Segments: []*corev1.NetworkSegment{observed}}
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, observedRequest,
		&corev1.NetworkSegmentList{NetworkSegments: []*corev1.NetworkSegment{observed}}, nil).Run(func(mock.Arguments) {
		events, err := manager.UpdateSubnetsInDB(ctx, site.ID, observedPage)
		require.NoError(t, err)
		require.Empty(t, events)
	})
	expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, observedRequest,
		&corev1.NetworkSegmentList{}, nil).Run(func(mock.Arguments) {
		testInterfaceDuringClaimRelease(t, dbSession, replacement, provider.ID)
	})
	events, err = manager.UpdateSubnetsInDB(ctx, site.ID, observedPage)
	require.NoError(t, err)
	require.Empty(t, events)
	_, err = subnetDAO.GetByID(ctx, nil, replacementID, nil)
	require.ErrorIs(t, err, cdb.ErrDoesNotExist)
	t.Run("failed child release retains both sibling prefixes", func(t *testing.T) {
		testChildClaimRollback(t, dbSession, block, claim)
	})

	t.Run("one page fences every drain before its final inventory", func(t *testing.T) {
		// Five distinct managed segments exceed the four concurrent Site calls.
		// Core removes them after the exact lookup, before confirming each fence.
		var rows []*cdbm.Subnet
		var ids []uuid.UUID
		var probesStarted atomic.Int32
		var blockedAtFirst, activeAtFifth int
		var firstProbeErr, fifthProbeErr error
		lookup := &corev1.NetworkSegmentsByIdsRequest{}
		page := &corev1.SubnetInventory{InventoryPage: &corev1.InventoryPage{CurrentPage: 1, TotalPages: 2}}
		for i := range 5 {
			parent := grantBlock(t, fmt.Sprintf("drain-%d", i), fmt.Sprintf("10.20.%d.0", 40+i))
			id := uuid.New()
			input := claim
			input.SubnetID, input.ControllerNetworkSegmentID = &id, &id
			input.IPv4BlockID, input.IPv4Prefix, input.IPv4Gateway = &parent.ID, &parent.Prefix, nil
			input.Name, input.Status = parent.Name, cdbm.SubnetStatusReady
			row, err := subnetDAO.Create(ctx, nil, input)
			require.NoError(t, err)
			rows = append(rows, row)
			ids = append(ids, row.ID)
			report := row.ToProto()
			report.Config.VpcId.Value = siteVpcID.String()
			report.Status = &corev1.NetworkSegmentStatus{TenantState: corev1.TenantState_TERMINATING}
			page.Segments = append(page.Segments, report)
			lookup.NetworkSegmentsIds = append(lookup.NetworkSegmentsIds, report.Id)
			request, err := row.CancelNetworkSegmentCreationRequest()
			require.NoError(t, err)
			expectSubnetCoreCall(t, siteClient, corev1.Forge_CancelNetworkSegmentCreation_FullMethodName, request, cancelled, nil).Run(func(mock.Arguments) {
				switch probesStarted.Add(1) {
				case 1:
					// Even the fifth segment must block interfaces if the Site budget
					// runs out before its batch gets to send a fence.
					_, blockedAtFirst, firstProbeErr = subnetDAO.GetAll(ctx, nil, cdbm.SubnetFilterInput{
						SubnetIDs: ids, Statuses: []string{cdbm.SubnetStatusError},
					}, cdbp.PageInput{}, nil)
				case 5:
					// At least one prior fence must already have finished and returned its
					// grant before the fifth starts. All five cannot be in flight together.
					_, activeAtFifth, fifthProbeErr = subnetDAO.GetAll(ctx, nil, cdbm.SubnetFilterInput{SubnetIDs: ids}, cdbp.PageInput{}, nil)
				}
			})
		}
		slices.SortFunc(lookup.NetworkSegmentsIds, func(a, b *corev1.NetworkSegmentId) int { return strings.Compare(a.Value, b.Value) })
		expectSubnetCoreCall(t, siteClient, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, lookup, &corev1.NetworkSegmentList{NetworkSegments: page.Segments}, nil)
		events, err := manager.UpdateSubnetsInDB(ctx, site.ID, page)
		require.NoError(t, err)
		require.Len(t, events, len(rows))
		require.NoError(t, firstProbeErr)
		require.Equal(t, len(rows), blockedAtFirst)
		require.NoError(t, fifthProbeErr)
		require.Less(t, activeAtFifth, len(rows))
		for _, row := range rows {
			_, err := subnetDAO.GetByID(ctx, nil, row.ID, nil)
			require.ErrorIs(t, err, cdb.ErrDoesNotExist)
			block, err := blockDAO.GetByID(ctx, nil, *row.IPv4BlockID, nil)
			require.NoError(t, err)
			require.False(t, block.FullGrant)
		}
	})
}

// testInterfaceDuringClaimRelease commits competing interface and IPAM transactions in
// both orders. A soft-deleted subnet still satisfies the interface table's foreign key.
func testInterfaceDuringClaimRelease(t *testing.T, session *cdb.Session, subnet *cdbm.Subnet, providerID uuid.UUID) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	// The release must see an interface committed across its row wait even
	// when a site uses repeatable read for ordinary transactions.
	t.Setenv("PGOPTIONS", `-c default_transaction_isolation=repeatable\ read`)
	releasingDB := testSubnetInitDB(t)
	defer releasingDB.Close()
	var isolation string
	require.NoError(t, releasingDB.DB.NewRaw("SHOW default_transaction_isolation").Scan(ctx, &isolation))
	require.Equal(t, "repeatable read", isolation)
	instance, err := cdbm.NewInstanceDAO(session).Create(ctx, nil, cdbm.InstanceCreateInput{
		Name: "attaching", TenantID: subnet.TenantID, InfrastructureProviderID: providerID, SiteID: subnet.SiteID,
		VpcID: subnet.VpcID, Status: cdbm.InstanceStatusReady, CreatedBy: subnet.CreatedBy,
	})
	require.NoError(t, err)
	input := cdbm.InterfaceCreateInput{InstanceID: instance.ID, SubnetID: &subnet.ID, IsPhysical: true, Status: cdbm.InterfaceStatusPending, CreatedBy: subnet.CreatedBy}
	interfaces := cdbm.NewInterfaceDAO(session)
	// Identify the actual blocked connection before allowing the other writer to commit.
	waiter := func(blocker int) int {
		t.Helper()
		var pid int
		require.Eventually(t, func() bool {
			err := session.DB.NewSelect().TableExpr("pg_catalog.pg_stat_activity").Column("pid").
				Where("datname = current_database() AND ? = ANY(pg_blocking_pids(pid))", blocker).Scan(ctx, &pid)
			return err == nil
		}, 5*time.Second, 10*time.Millisecond)
		return pid
	}
	backendPID := func(tx *cdb.Tx) int {
		t.Helper()
		var pid int
		require.NoError(t, tx.GetBunTx().NewSelect().ColumnExpr("pg_backend_pid()").Scan(ctx, &pid))
		return pid
	}
	type release struct {
		ok  bool
		err error
	}
	workerCtx, stopWorkers := context.WithCancel(ctx)
	var workers sync.WaitGroup
	// If a lock observation fails, join the cancelled queries before exposing
	// a different database state by rolling back the fixture's lock.
	finish := func(holder *cdb.Tx) {
		stopWorkers()
		workers.Wait()
		_ = holder.Rollback()
	}
	releaseClaim := func() <-chan release {
		done := make(chan release, 1)
		workers.Go(func() {
			ok, err := ipam.ReleaseSubnetClaim(workerCtx, releasingDB, subnet, subnet.Status)
			done <- release{ok: ok, err: err}
		})
		return done
	}

	// The writer arrives first. Once the lock clears, release must see its committed
	// interface and retain the full grant, even though Core already confirmed absence.
	writer, err := cdb.BeginTx(ctx, session, nil)
	require.NoError(t, err)
	defer finish(writer)
	created, err := interfaces.Create(ctx, writer, input)
	require.NoError(t, err)
	waitingRelease := releaseClaim()
	waiter(backendPID(writer))
	require.NoError(t, writer.Commit())
	res := <-waitingRelease
	require.False(t, res.ok)
	require.ErrorIs(t, res.err, ipam.ErrSubnetInUse)
	block, err := cdbm.NewIPBlockDAO(session).GetByID(ctx, nil, *subnet.IPv4BlockID, nil)
	require.NoError(t, err)
	require.True(t, block.FullGrant)
	require.NoError(t, interfaces.Delete(ctx, nil, created.ID))

	// Pause final release at the block after it has locked the subnet. A later
	// instance can still see the old Ready row, but must wait and reject its attachment.
	gate, err := cdb.BeginTx(ctx, session, nil)
	require.NoError(t, err)
	defer finish(gate)
	_, err = cdbm.NewIPBlockDAO(session).GetByIDForUpdate(ctx, gate, *subnet.IPv4BlockID)
	require.NoError(t, err)
	waitingRelease = releaseClaim()
	releasePID := waiter(backendPID(gate))
	attached := make(chan error, 1)
	workers.Go(func() {
		_, err := interfaces.CreateMultiple(workerCtx, nil, []cdbm.InterfaceCreateInput{input})
		attached <- err
	})
	waiter(releasePID)
	require.NoError(t, gate.Commit())
	res = <-waitingRelease
	require.NoError(t, res.err)
	require.True(t, res.ok)
	var notReady *cdbm.SubnetNotReadyError
	require.ErrorAs(t, <-attached, &notReady)
	require.Equal(t, subnet.ID, notReady.SubnetID)
	inUse, err := session.DB.NewSelect().Model((*cdbm.Interface)(nil)).Where("ifc.subnet_id = ?", subnet.ID).Exists(ctx)
	require.NoError(t, err)
	require.False(t, inUse)
	block, err = cdbm.NewIPBlockDAO(session).GetByID(ctx, nil, *subnet.IPv4BlockID, nil)
	require.NoError(t, err)
	require.False(t, block.FullGrant)
}
