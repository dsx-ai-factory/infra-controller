// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package subnet

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"math/rand/v2"
	"net/netip"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	temporalEnums "go.temporal.io/api/enums/v1"
	"go.temporal.io/sdk/activity"
	"go.temporal.io/sdk/client"
	"go.temporal.io/sdk/temporal"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
	cwm "github.com/NVIDIA/infra-controller/rest-api/workflow/internal/metrics"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"
)

// reconcileClaims checks changes against Core before updating REST's original IPAM claims.
// The final page lists IDs from the Site's earlier snapshot. Refresh only the
// affected IDs before treating a fenced segment as physically removed. Include
// exact matches from the page body in listed before checking for omissions.
func (ms ManageSubnet) reconcileClaims(ctx context.Context, site *cdbm.Site, inventory *corev1.SubnetInventory, saved map[string]*cdbm.Subnet, listed map[uuid.UUID]bool) ([]cwm.InventoryObjectLifecycleEvent, error) {
	logger := log.With().Str("siteID", site.ID.String()).Logger()
	requested := make(map[string]*cdbm.Subnet)
	drainReports := make(map[string]*corev1.NetworkSegment)
	compareMessages := make(map[string]string)
	// A concurrent write can make the original page match REST without settling
	// the admission change. Refresh its claims on the single activity retry.
	retrying := activity.IsActivity(ctx) && activity.GetInfo(ctx).Attempt > 1
	for _, report := range inventory.Segments {
		// Older inventory may capitalize a UUID. The cloud and fresh Core
		// projections both use the canonical lowercase form.
		id := strings.ToLower(report.GetId().GetValue())
		s := saved[id]
		if s == nil || s.ClaimedVpcID == nil || requested[id] != nil {
			continue
		}
		listed[s.ID] = true
		if s.Status == cdbm.SubnetStatusDeleting {
			continue
		}
		status, message := cdbm.SubnetStatusFromCore(report.GetStatus())
		if drainingClaim(report) {
			// A segment can start draining before REST ever observes it Ready.
			// Keep this positive report for identity validation if the fresh lookup is empty.
			drainReports[id] = report
		}
		if !retrying && s.Status == status && changedClaimMTU(s, report) == nil && !s.IsMissingOnSite && s.ValidateSiteSegment(report) == nil {
			if status != cdbm.SubnetStatusProvisioning && status != cdbm.SubnetStatusError {
				continue
			}
			// These REST statuses each cover several Site messages. Check the last
			// saved messages together before spending a Site call on an unchanged page.
			compareMessages[id] = message
		}
		requested[id] = s
	}
	if len(compareMessages) > 0 {
		last, err := cdbm.NewStatusDetailDAO(ms.dbSession).GetRecentByEntityIDs(ctx, nil, slices.Collect(maps.Keys(compareMessages)), 1)
		if err != nil {
			logger.Warn().Err(err).Msg("could not compare subnet status details, refreshing from Core")
		}
		for _, detail := range last {
			if detail.Message != nil && *detail.Message == compareMessages[detail.EntityID] {
				delete(requested, detail.EntityID)
			}
		}
	}

	// Newly created subnets can still be in flight when the Site collects inventory.
	outsideCreationGrace := func(s *cdbm.Subnet) bool {
		return !s.IsMissingOnSite && !site.IsTimeWithinStaleInventoryThreshold(s.Created)
	}
	if util.ShouldReconcileDeletions(inventory.GetInventoryPage()) {
		for _, s := range saved {
			if s.ClaimedVpcID == nil || listed[s.ID] || s.Status == cdbm.SubnetStatusPending {
				continue
			}
			// A Ready subnet can already accept interfaces. Check its absence even if it was just created.
			if s.Status == cdbm.SubnetStatusReady || s.Status == cdbm.SubnetStatusDeleting || outsideCreationGrace(s) {
				requested[s.GetSiteID().String()] = s
			}
		}
	}
	if len(requested) == 0 {
		return nil, nil
	}

	// Site confirmation gets the remaining time after ordinary inventory, with five
	// seconds at the end of the activity to save confirmed changes and return events.
	siteDeadline := time.Now().Add(cutil.WorkflowContextTimeout)
	deadline, hasDeadline := ctx.Deadline()
	if hasDeadline && deadline.Add(-5*time.Second).Before(siteDeadline) {
		siteDeadline = deadline.Add(-5 * time.Second)
	}
	siteCtx, cancel := context.WithDeadline(ctx, siteDeadline)
	defer cancel()
	tc, err := ms.siteClientPool.GetClientByID(site.ID)
	if err != nil {
		return nil, fmt.Errorf("get Site client to confirm subnet claims: %w", err)
	}
	// A slow Site may confirm only the first batch. Give every claim a chance
	// to be checked when the next inventory arrives.
	ids := slices.Collect(maps.Keys(requested))
	rand.Shuffle(len(ids), func(i, j int) { ids[i], ids[j] = ids[j], ids[i] })
	current, lookupErr := currentClaimSegments(siteCtx, tc, ids)
	var claimErr error

	var events []cwm.InventoryObjectLifecycleEvent
	release := func(s *cdbm.Subnet) {
		released, err := ipam.ReleaseSubnetClaim(ctx, ms.dbSession, s, cdbm.SubnetStatusDeleting)
		if err != nil {
			logger.Warn().Err(err).Str("subnetID", s.ID.String()).Msg("could not release subnet claim")
			claimErr = err
		} else if released {
			events = append(events, cwm.InventoryObjectLifecycleEvent{ObjectID: s.ID, Deleted: cutil.GetPtr(time.Now())})
		}
	}
	const missingMessage = "Subnet is missing on Site"
	markClaimError := func(s *cdbm.Subnet, message string, missing *bool, eligible bool) {
		err := cdb.WithTx(ctx, ms.dbSession, func(tx *cdb.Tx) error {
			row, matches, err := ms.lockObservedSubnet(ctx, tx, s, cdbm.SubnetStatusError, message)
			if err != nil || row == nil {
				return err
			}
			if row.Status == cdbm.SubnetStatusDeleting || row.ClaimedVpcID == nil || *row.ClaimedVpcID != *s.ClaimedVpcID {
				return nil
			}
			if matches && eligible {
				return ms.saveObservedStatus(ctx, tx, row.ID, cdbm.SubnetStatusError, message, missing)
			}
			// Keep the current status, metadata and grant. Advancing the locked
			// revision makes an older Ready reply check Core again, even if a
			// concurrent PATCH changed the row while we awaited this response.
			_, err = cdbm.NewSubnetDAO(ms.dbSession).Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: row.ID, Status: &row.Status})
			return err
		})
		if err != nil {
			logger.Warn().Err(err).Str("subnetID", s.ID.String()).Msg("could not record subnet claim error")
			claimErr = err
		}
	}
	apply := func(s *cdbm.Subnet, report *corev1.NetworkSegment) {
		readyAt, err := ms.applyClaimReport(ctx, s, report)
		if err != nil {
			logger.Warn().Err(err).Str("subnetID", s.ID.String()).Msg("could not apply Core subnet report")
			claimErr = err
		} else if readyAt != nil {
			events = append(events, cwm.InventoryObjectLifecycleEvent{ObjectID: s.ID, Created: readyAt})
		}
	}
	var drains []string
	for id, report := range current {
		s := requested[id]
		if s.Status == cdbm.SubnetStatusDeleting {
			// REST records Deleting only after Core has retired this ID.
			if report == nil {
				release(s)
			}
			continue
		}
		if report == nil {
			// A matching drain can still be fenced after physical removal.
			// Otherwise exact absence closes admission, even when a stale page listed the ID.
			report = drainReports[id]
			if report == nil || s.ValidateSiteSegment(report) != nil {
				markMissing := !listed[s.ID] || s.Status == cdbm.SubnetStatusReady || (s.Status == cdbm.SubnetStatusProvisioning && outsideCreationGrace(s))
				markClaimError(s, missingMessage, cutil.GetPtr(true), markMissing)
				continue
			}
		} else {
			err := s.ValidateSiteSegment(report)
			if err != nil {
				if hasSegmentIdentity(report.GetConfig()) {
					// Core returned a different segment for this ID. Keep its original
					// grant, but stop admitting interfaces until the saved identity returns.
					markClaimError(s, "Site segment does not match the reserved subnet identity", nil, s.Status == cdbm.SubnetStatusReady)
				}
				logger.Warn().Err(err).Str("subnetID", s.ID.String()).Msg("retaining the original subnet claim")
				continue
			}
			if !listed[s.ID] && !drainingClaim(report) {
				// An omission lookup checks whether interfaces can attach.
				// A matching segment with unchanged admission needs no write.
				ready := report.GetStatus().GetTenantState() == corev1.TenantState_READY
				if report.GetStatus() == nil || ready == (s.Status == cdbm.SubnetStatusReady) {
					continue
				}
			}
		}
		if drainingClaim(report) {
			// The exact lookup found the matching segment draining, or confirmed
			// it is absent after a matching drain report. Both block attachment
			// while Core settles the original create. Only the fence permits release.
			row, err := ms.recordClaimDrain(ctx, s, report, cdbm.SubnetStatusError,
				"The Site reported deletion of this Subnet. New interfaces cannot attach while deletion is being confirmed")
			if err != nil {
				logger.Warn().Err(err).Str("subnetID", s.ID.String()).Msg("could not block attachment to a draining subnet")
				claimErr = err
				continue
			}
			if row == nil || row.Status == cdbm.SubnetStatusDeleting {
				continue
			}
			requested[id] = row
			drains = append(drains, id)
			drainReports[id] = report
		} else {
			apply(s, report)
		}
	}

	// The Site can drain several segments on one page. Bound the number of
	// concurrent fence calls and save each batch before starting the next.
	const maxParallelDrainProbes = 4
	for batch := range slices.Chunk(drains, maxParallelDrainProbes) {
		deadlineErr := siteCtx.Err()
		if deadlineErr != nil {
			return events, errors.Join(lookupErr, claimErr, deadlineErr)
		}
		settled := make([]*corev1.CancelNetworkSegmentCreationResponse, len(batch))
		fenceErrors := make([]error, len(batch))
		var probes sync.WaitGroup
		for i, id := range batch {
			probes.Go(func() {
				settled[i], fenceErrors[i] = fenceClaim(siteCtx, tc, requested[id])
			})
		}
		probes.Wait()
		for i, id := range batch {
			s := requested[id]
			if fenceErrors[i] != nil {
				logger.Warn().Err(fenceErrors[i]).Str("subnetID", s.ID.String()).Msg("could not confirm Site-initiated subnet deletion")
				claimErr = fenceErrors[i]
				continue
			}
			removed := settled[i].GetCancelled() != nil
			report := settled[i].GetCreatedSegment()
			if removed {
				// The segment disappeared between the exact lookup and the fence.
				report = drainReports[id]
			} else if !drainingClaim(report) {
				apply(s, report)
				continue
			}
			message := "The Site is deleting this Subnet. Its IP prefix stays reserved until deletion finishes"
			if removed {
				message = "The Site confirmed removal of this Subnet. Its IP prefix is awaiting release"
			}
			_, err := ms.recordClaimDrain(ctx, s, report, cdbm.SubnetStatusDeleting, message)
			if err != nil {
				logger.Warn().Err(err).Str("subnetID", s.ID.String()).Msg("could not save confirmed subnet deletion")
				claimErr = err
				continue
			}
			if removed {
				release(s)
			}
		}
	}
	return events, errors.Join(lookupErr, claimErr)
}

// hasSegmentIdentity distinguishes a conflicting exact lookup from an incomplete
// response. A known non-Tenant type alone excludes the original Tenant claim.
func hasSegmentIdentity(config *corev1.NetworkSegmentConfig) bool {
	switch config.GetSegmentType() {
	case corev1.NetworkSegmentType_ADMIN, corev1.NetworkSegmentType_UNDERLAY, corev1.NetworkSegmentType_HOST_INBAND:
		return true
	case corev1.NetworkSegmentType_TENANT:
		_, err := uuid.Parse(config.GetVpcId().GetValue())
		if err != nil || len(config.GetPrefixes()) == 0 {
			return false
		}
		for _, prefix := range config.GetPrefixes() {
			cidr, err := netip.ParsePrefix(prefix.GetPrefix())
			if err != nil || cidr != cidr.Masked() {
				return false
			}
		}
		return true
	default:
		return false
	}
}

// drainingClaim reports both Core deletion states. Either state can still have a segment row.
func drainingClaim(report *corev1.NetworkSegment) bool {
	state := report.GetStatus().GetTenantState()
	return state == corev1.TenantState_TERMINATING || state == corev1.TenantState_TERMINATED
}

// recordClaimDrain locks the current claim before blocking new interfaces or recording
// a confirmed fence. Only a confirmed fence can mark the claim Deleting.
func (ms ManageSubnet) recordClaimDrain(ctx context.Context, snapshot *cdbm.Subnet, observed *corev1.NetworkSegment, status, message string) (*cdbm.Subnet, error) {
	return cdb.WithTxResult(ctx, ms.dbSession, func(tx *cdb.Tx) (*cdbm.Subnet, error) {
		dao := cdbm.NewSubnetDAO(ms.dbSession)
		row, err := dao.GetByIDForUpdate(ctx, tx, snapshot.ID)
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, nil
		}
		if err != nil {
			return nil, err
		}
		if row.SiteID != snapshot.SiteID || row.TenantID != snapshot.TenantID || row.VpcID != snapshot.VpcID ||
			row.IPv4BlockID == nil || snapshot.IPv4BlockID == nil || *row.IPv4BlockID != *snapshot.IPv4BlockID {
			return nil, cdbm.ErrSubnetCreationConflict
		}
		err = row.ValidateSiteSegment(observed)
		if err != nil {
			return nil, err
		}
		if row.Status == cdbm.SubnetStatusDeleting {
			return row, nil
		}
		if status == cdbm.SubnetStatusError && row.Status != cdbm.SubnetStatusReady {
			// It already blocks interfaces. Advance Updated so an older Ready report
			// cannot reopen admission, leaving its status history and other fields intact.
			return dao.Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: row.ID, Status: &row.Status})
		}
		row, err = dao.Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: row.ID, Status: &status, IsMissingOnSite: cutil.GetPtr(false)})
		if err != nil {
			return nil, err
		}
		_, err = cdbm.NewStatusDetailDAO(ms.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: row.ID.String(), Status: status, Message: &message})
		return row, err
	})
}

// fenceClaim reserves the exact ID of a segment Core just reported as draining.
func fenceClaim(ctx context.Context, tc client.Client, subnet *cdbm.Subnet) (*corev1.CancelNetworkSegmentCreationResponse, error) {
	var reply corev1.CancelNetworkSegmentCreationResponse
	request, err := subnet.CancelNetworkSegmentCreationRequest()
	if err != nil {
		return nil, err
	}
	// Join any inventory worker already waiting for this segment's fence.
	opts := client.StartWorkflowOptions{
		ID:                       "core-grpc-subnet-fence-" + request.Id.Value,
		WorkflowIDConflictPolicy: temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING,
	}
	err = callCore(ctx, tc, opts, corev1.Forge_CancelNetworkSegmentCreation_FullMethodName, request, &reply)
	if err != nil {
		return nil, err
	}
	if reply.GetCancelled() == nil && reply.GetCreatedSegment() == nil {
		return nil, errors.New("missing subnet settlement result from Core")
	}
	return &reply, nil
}

// currentClaimSegments includes an ID with a nil value only when a successful exact
// lookup omitted it. Core returns draining segments until their rows are physically removed.
func currentClaimSegments(ctx context.Context, tc client.Client, ids []string) (map[string]*corev1.NetworkSegment, error) {
	// Match the Site agent's ordinary cloud page size, including when many Deleting
	// claims are absent from the last inventory page.
	batchSize := 25
	current := make(map[string]*corev1.NetworkSegment, len(ids))
	for len(ids) > 0 {
		batch := ids[:min(batchSize, len(ids))]
		request := &corev1.NetworkSegmentsByIdsRequest{}
		// Keep the traversal order if Core asks us to split this batch.
		for _, id := range slices.Sorted(slices.Values(batch)) {
			request.NetworkSegmentsIds = append(request.NetworkSegmentsIds, &corev1.NetworkSegmentId{Value: id})
		}
		var reply corev1.NetworkSegmentList
		opts := client.StartWorkflowOptions{ID: "core-grpc-subnet-inventory-" + uuid.NewString()}
		err := callCore(ctx, tc, opts, corev1.Forge_FindNetworkSegmentsByIds_FullMethodName, request, &reply)
		if err != nil {
			// For nonempty, valid UUIDs Core returns InvalidArgument when the site's
			// configured max_find_by_ids is smaller. Retain the smaller size for this pass.
			var siteErr *temporal.ApplicationError
			if len(batch) > 1 && errors.As(err, &siteErr) && (siteErr.Type() == swe.ErrTypeNICoInvalidArgument || siteErr.Type() == swe.ErrTypeCarbideInvalidArgument) {
				batchSize = (len(batch) + 1) / 2
				continue
			}
			return current, fmt.Errorf("refresh subnet claims: %w", err)
		}
		reports := make(map[string]*corev1.NetworkSegment, len(reply.NetworkSegments))
		for _, segment := range reply.NetworkSegments {
			id := strings.ToLower(segment.GetId().GetValue())
			if !slices.Contains(batch, id) {
				return current, errors.New("unexpected subnet ID in Core response")
			}
			if reports[id] != nil {
				return current, errors.New("duplicate subnet ID in Core response")
			}
			reports[id] = segment
		}
		for _, id := range batch {
			current[id] = reports[id]
		}
		ids = ids[len(batch):]
	}
	return current, nil
}

// applyClaimReport saves a live Core observation if the REST row still matches the
// one we read before the call. A new Ready event uses the committed status detail's timestamp.
func (ms ManageSubnet) applyClaimReport(ctx context.Context, snapshot *cdbm.Subnet, report *corev1.NetworkSegment) (*time.Time, error) {
	// A managed subnet can admit interfaces only after the Site confirms readiness.
	if report.GetStatus() == nil {
		return nil, errors.New("missing managed subnet status in Core response")
	}
	return cdb.WithTxResult(ctx, ms.dbSession, func(tx *cdb.Tx) (*time.Time, error) {
		status, message := cdbm.SubnetStatusFromCore(report.GetStatus())
		s, matches, err := ms.lockObservedSubnet(ctx, tx, snapshot, status, message)
		if err != nil || !matches || s.Status == cdbm.SubnetStatusDeleting {
			return nil, err
		}
		err = s.ValidateSiteSegment(report)
		if err != nil {
			return nil, err
		}
		details := cdbm.NewStatusDetailDAO(ms.dbSession)
		changeDetail := s.Status != status
		if !changeDetail && (status == cdbm.SubnetStatusProvisioning || status == cdbm.SubnetStatusError) {
			last, _, err := details.GetAll(ctx, tx, cdbm.StatusDetailFilterInput{EntityIDs: []string{s.ID.String()}}, cdbp.PageInput{Limit: cutil.GetPtr(1)})
			if err != nil {
				return nil, err
			}
			changeDetail = len(last) == 0 || last[0].Message == nil || *last[0].Message != message
		}
		mtu := changedClaimMTU(s, report)
		if !changeDetail && !s.IsMissingOnSite && mtu == nil {
			return nil, nil
		}
		_, err = cdbm.NewSubnetDAO(ms.dbSession).Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: s.ID, Status: &status, Mtu: mtu, IsMissingOnSite: cutil.GetPtr(false)})
		if err != nil || !changeDetail {
			return nil, err
		}
		detail, err := details.Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: s.ID.String(), Status: status, Message: &message})
		if err != nil || status != cdbm.SubnetStatusReady {
			return nil, err
		}
		return &detail.Created, nil
	})
}

// lockObservedSubnet returns the locked row and whether the snapshot still applies.
// A stale managed observation needs a fresh Core lookup only if it disagrees
// with the locked row about whether interfaces can attach.
func (ms ManageSubnet) lockObservedSubnet(ctx context.Context, tx *cdb.Tx, snapshot *cdbm.Subnet, reportedStatus, message string) (*cdbm.Subnet, bool, error) {
	row, err := cdbm.NewSubnetDAO(ms.dbSession).GetByIDForUpdate(ctx, tx, snapshot.ID)
	if err != nil {
		if snapshot.ClaimedVpcID != nil && errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, false, nil
		}
		return nil, false, err
	}
	if row.Status == snapshot.Status && (snapshot.ClaimedVpcID == nil || row.Updated.Equal(snapshot.Updated)) {
		return row, true, nil
	}
	if snapshot.ClaimedVpcID != nil && row.Status != cdbm.SubnetStatusDeleting && (row.Status == cdbm.SubnetStatusReady) != (reportedStatus == cdbm.SubnetStatusReady) {
		return nil, false, fmt.Errorf("subnet %s changed before inventory could record %q", row.ID, message)
	}
	return row, false, nil
}

// changedClaimMTU returns the reported update to a claim. An omitted MTU preserves its saved value.
func changedClaimMTU(s *cdbm.Subnet, report *corev1.NetworkSegment) *int {
	cfg := report.GetConfig()
	if cfg == nil || cfg.Mtu == nil || (s.MTU != nil && *s.MTU == int(cfg.GetMtu())) {
		return nil
	}
	return cutil.GetPtr(int(cfg.GetMtu()))
}

// callCore uses the same timeouts as the Site proxy. Its caller shares one deadline
// across the page, with time left to save confirmed results in the cloud database.
func callCore(ctx context.Context, tc client.Client, opts client.StartWorkflowOptions, method string, request, reply proto.Message) error {
	err := ctx.Err()
	if err != nil {
		return err
	}
	payload, err := protojson.Marshal(request)
	if err != nil {
		return err
	}
	opts.TaskQueue = queue.SiteTaskQueue
	opts.WorkflowExecutionTimeout = grpcproxy.WorkflowExecutionTimeout
	run, err := tc.ExecuteWorkflow(ctx, opts, grpcproxy.Core.WorkflowName, grpcproxy.Request{FullMethod: method, RequestJSON: payload})
	if err != nil {
		return err
	}
	var response grpcproxy.Response
	err = run.Get(ctx, &response)
	if err != nil {
		return err
	}
	return (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(response.ResponseJSON, reply)
}
