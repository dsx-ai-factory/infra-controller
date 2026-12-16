// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package vpcprefix

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"maps"
	"net/netip"
	"path"
	"slices"
	"strings"
	"time"

	"github.com/google/uuid"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"

	"go.temporal.io/sdk/client"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"

	sc "github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/util"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"

	cwutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
)

// ManageVpcPrefix is an activity wrapper for managing VPC Prefix lifecycle that allows
// injecting DB access
type ManageVpcPrefix struct {
	dbSession      *cdb.Session
	siteClientPool *sc.ClientPool
}

// Activity functions
// UpdateVpcPrefixesInDB is a Temporal activity that takes a collection of VPC Prefix data pushed by Site Agent and updates the DB
func (mvp ManageVpcPrefix) UpdateVpcPrefixesInDB(ctx context.Context, siteID uuid.UUID, vpcPrefixInventory *corev1.VpcPrefixInventory) error {
	logger := log.With().Str("Activity", "UpdateVpcPrefixesInDB").Str("Site ID", siteID.String()).Logger()

	logger.Info().Msg("starting activity")

	stDAO := cdbm.NewSiteDAO(mvp.dbSession)

	site, err := stDAO.GetByID(ctx, nil, siteID, nil, false, false)
	if err != nil {
		if err == cdb.ErrDoesNotExist {
			logger.Warn().Err(err).Msg("received VPC Prefix inventory for unknown or deleted Site")
		} else {
			logger.Error().Err(err).Msg("failed to retrieve Site from DB")
		}
		return err
	}

	if vpcPrefixInventory.InventoryStatus == corev1.InventoryStatus_INVENTORY_STATUS_FAILED {
		logger.Warn().Msg("received failed inventory status from Site Agent, skipping inventory processing")
		return nil
	}

	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(mvp.dbSession)
	sdDAO := cdbm.NewStatusDetailDAO(mvp.dbSession)

	existingVpcPrefixes, _, err := vpcPrefixDAO.GetAll(ctx, nil, cdbm.VpcPrefixFilterInput{SiteIDs: []uuid.UUID{site.ID}}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("failed to get VPC Prefixes for Site from DB")
		return err
	}

	// Construct a map of Controller VPC Prefix ID to VPC Prefix
	existingVpcPrefixIDMap := make(map[string]*cdbm.VpcPrefix)
	for _, vpcPrefix := range existingVpcPrefixes {
		curVpcPrefix := vpcPrefix
		existingVpcPrefixIDMap[vpcPrefix.ID.String()] = &curVpcPrefix
	}

	reportedVpcPrefixIDMap := map[uuid.UUID]bool{}

	if vpcPrefixInventory.InventoryPage != nil {
		logger.Info().Msgf("Received VPC Prefix inventory page: %d of %d, page size: %d, total count: %d",
			vpcPrefixInventory.InventoryPage.CurrentPage, vpcPrefixInventory.InventoryPage.TotalPages,
			vpcPrefixInventory.InventoryPage.PageSize, vpcPrefixInventory.InventoryPage.TotalItems)

		for _, strId := range vpcPrefixInventory.InventoryPage.ItemIds {
			id, serr := uuid.Parse(strId)
			if serr != nil {
				logger.Error().Err(serr).Str("ID", strId).Msg("failed to parse VPC Prefix ID from inventory page")
				continue
			}
			reportedVpcPrefixIDMap[id] = true
		}
	}

	operatorRoots, err := mvp.findUnlinkedOperatorRoots(ctx, site.ID, vpcPrefixInventory.VpcPrefixes, existingVpcPrefixIDMap)
	if err != nil {
		logger.Warn().Err(err).Msg("could not verify unlinked SitePrefixes in Core, deferring affected VPC Prefix recovery")
	}

	// Iterate through VpcPrefix Inventory and update DB
	for _, controllerVpcPrefix := range vpcPrefixInventory.VpcPrefixes {
		if controllerVpcPrefix == nil || controllerVpcPrefix.GetId().GetValue() == "" {
			logger.Error().Msg("received VPC Prefix inventory entry with missing controller ID, skipping")
			continue
		}

		controllerVpcPrefixID := controllerVpcPrefix.GetId().GetValue()
		slogger := logger.With().Str("VPC Prefix Controller ID", controllerVpcPrefixID).Logger()
		vpcPrefix := existingVpcPrefixIDMap[controllerVpcPrefixID]

		// No active REST row for this inventory VPC Prefix: create one or undelete a soft-deleted match,
		// then fall through so the main inventory loop applies Site-reported status updates.
		if vpcPrefix == nil {
			// Inventory pushes are unordered Temporal workflows. A stale snapshot can still list a
			// just-deleted prefix as TERMINATING/TERMINATED (or even READY). Never create/undelete
			// from a terminal Site status, since that re-claims IPAM and resurrects a user delete.
			reportedStatus, _ := getControllerVpcPrefixStatus(controllerVpcPrefix.GetStatus())
			if reportedStatus == cdbm.VpcPrefixStatusDeleting || reportedStatus == cdbm.VpcPrefixStatusDeleted {
				slogger.Info().Msgf("skipping create or undelete of VPC Prefix from Site inventory: Site reports status %s", reportedStatus)
				continue
			}

			vpcPrefix = mvp.createOrUpdateVpcPrefixFromSite(ctx, site, operatorRoots, controllerVpcPrefix)
			if vpcPrefix == nil {
				continue
			}

			// Keep in-memory maps in sync so later inventory entries and missing-on-Site detection see this VPC Prefix.
			existingVpcPrefixIDMap[vpcPrefix.ID.String()] = vpcPrefix
			logger.Info().Str("VPC Prefix ID", vpcPrefix.ID.String()).Msg("created or undeleted VPC Prefix from Site inventory")
		}

		reportedVpcPrefixIDMap[vpcPrefix.ID] = true

		// Runs before the missing flag and status updates below, which change the
		// row's Updated time.
		if controllerVpcPrefix.Metadata != nil {
			serr := mvp.updateVpcPrefixMetadataFromSite(ctx, site, vpcPrefix, controllerVpcPrefix)
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to update VPC Prefix name and labels from Site")
			}
		}

		// Reset missing flag if necessary
		var isMissingOnSite *bool
		if vpcPrefix.IsMissingOnSite {
			isMissingOnSite = cwutil.GetPtr(false)
		}

		if isMissingOnSite != nil {
			_, serr := vpcPrefixDAO.Update(ctx, nil, cdbm.VpcPrefixUpdateInput{VpcPrefixID: vpcPrefix.ID, IsMissingOnSite: isMissingOnSite})
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to update missing on Site flag/controller VPC Prefix ID in DB")
				continue
			}
		}

		// Update local status from the Controller tenant state reported in inventory.
		status, statusMessage := getControllerVpcPrefixStatus(controllerVpcPrefix.GetStatus())
		if vpcPrefix.Status == cdbm.VpcPrefixStatusDeleting && status != cdbm.VpcPrefixStatusDeleting && status != cdbm.VpcPrefixStatusDeleted {
			continue
		}

		if vpcPrefix.Status != status {
			err = mvp.updateVpcPrefixStatusInDB(ctx, vpcPrefix, status, statusMessage)
			if err != nil {
				slogger.Error().Err(err).Msg("failed to update VPC Prefix status detail in DB")
			}
		} else {
			latestsd, _, serr := sdDAO.GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{vpcPrefix.ID.String()}}, cdbp.PageInput{Limit: cwutil.GetPtr(1)})
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to retrieve latest Status Detail for VPC Prefix")
			} else if len(latestsd) == 0 || latestsd[0].Message == nil || *latestsd[0].Message != statusMessage {
				err = mvp.updateVpcPrefixStatusInDB(ctx, vpcPrefix, status, statusMessage)
				if err != nil {
					slogger.Error().Err(err).Msg("failed to update VPC Prefix status detail in DB")
				}
			}
		}

	}

	// Populate list of VpcPrefixes that were not found
	vpcPrefixesToDelete := []*cdbm.VpcPrefix{}

	// If inventory paging is enabled, we only need to do this once and we do it on the last page
	if util.ShouldReconcileDeletions(vpcPrefixInventory.GetInventoryPage()) {
		for _, vpcPrefix := range existingVpcPrefixIDMap {
			found := false

			_, found = reportedVpcPrefixIDMap[vpcPrefix.ID]
			if !found {
				// The VpcPrefix was not found in the VpcPrefix Inventory, so add it to list of VpcPrefixes to potentially terminate
				vpcPrefixesToDelete = append(vpcPrefixesToDelete, vpcPrefix)
			}
		}
	}

	// Loop through VpcPrefixes for deletion
	for _, vpcPrefix := range vpcPrefixesToDelete {
		slogger := logger.With().Str("VPC Prefix ID", vpcPrefix.ID.String()).Logger()

		// If the VpcPrefix was already deleting or deleted, we can remove it from the DB.
		if vpcPrefix.Status == cdbm.VpcPrefixStatusDeleting || vpcPrefix.Status == cdbm.VpcPrefixStatusDeleted {
			// The helper reloads the resource and allocation after acquiring their shared lock.
			tx, terr := cdb.BeginTx(ctx, mvp.dbSession, &sql.TxOptions{Isolation: sql.LevelReadCommitted})
			if terr != nil {
				slogger.Error().Err(terr).Msg("failed to start transaction")
				return terr
			}

			serr := mvp.deleteVpcPrefixFromDB(ctx, tx, vpcPrefix, slogger)
			if serr != nil {
				if errors.Is(serr, cdb.ErrXactAdvisoryLockFailed) {
					slogger.Info().Msg("deferring VPC Prefix cleanup while its Tenant IP Block is in use")
				} else {
					slogger.Error().Err(serr).Msg("failed to delete VPC Prefix from DB")
				}
				terr := tx.Rollback()
				if terr != nil {
					slogger.Error().Err(terr).Msg("failed to rollback transaction")
				}
			} else {
				err = tx.Commit()
				if err != nil {
					slogger.Error().Err(err).Msg("error committing VPC Prefix delete transaction to DB")
				}
			}
		} else {
			// Was this created within inventory receipt interval? If so, we may be processing an older inventory
			if site.IsTimeWithinStaleInventoryThreshold(vpcPrefix.Created) {
				continue
			}

			// Set isMissingOnSite flag to true and update status, user can decide on deletion
			_, serr := vpcPrefixDAO.Update(ctx, nil, cdbm.VpcPrefixUpdateInput{VpcPrefixID: vpcPrefix.ID, IsMissingOnSite: cwutil.GetPtr(true)})
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to set missing on Site flag in DB")
				continue
			}

			serr = mvp.updateVpcPrefixStatusInDB(ctx, vpcPrefix, cdbm.VpcPrefixStatusError, "VPC Prefix is missing on Site")
			if serr != nil {
				slogger.Error().Err(serr).Msg("failed to update VPC Prefix status detail in DB")
			}
		}
	}

	return nil
}

// findUnlinkedOperatorRoots looks up the authority of the page's missing parents,
// before recovery opens any transaction. A missing tenant root must wait for publication.
func (mvp ManageVpcPrefix) findUnlinkedOperatorRoots(ctx context.Context, siteID uuid.UUID, entries []*corev1.VpcPrefix, existing map[string]*cdbm.VpcPrefix) (map[uuid.UUID]netip.Prefix, error) {
	type candidate struct {
		parent, vpc uuid.UUID
		prefix      netip.Prefix
	}
	var candidates []candidate
	missing := make(map[uuid.UUID]bool)
	for _, entry := range entries {
		if entry.GetSitePrefixId() == nil || existing[entry.GetId().GetValue()] != nil {
			continue
		}
		parent, err := uuid.Parse(entry.GetSitePrefixId().GetValue())
		var reported cdbm.VpcPrefix
		reported.FromProto(entry)
		prefix, prefixErr := netip.ParsePrefix(reported.Prefix)
		if err != nil || parent == uuid.Nil || reported.ID == uuid.Nil || reported.VpcID == uuid.Nil || prefixErr != nil || prefix != prefix.Masked() {
			continue
		}
		status, _ := getControllerVpcPrefixStatus(entry.GetStatus())
		if status != cdbm.VpcPrefixStatusDeleting && status != cdbm.VpcPrefixStatusDeleted {
			missing[parent] = true
			candidates = append(candidates, candidate{parent, reported.VpcID, prefix})
		}
	}
	if len(missing) == 0 {
		return nil, nil
	}
	blocks, _, err := cdbm.NewIPBlockDAO(mvp.dbSession).GetAll(ctx, nil, cdbm.IPBlockFilterInput{
		SiteIDs: []uuid.UUID{siteID}, SitePrefixIDs: slices.Collect(maps.Keys(missing)),
	}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		return nil, err
	}
	for _, block := range blocks {
		delete(missing, *block.SitePrefixID)
	}
	if len(missing) == 0 {
		return nil, nil
	}

	// A reverse lookup can help only when the VPC's tenant has a provider grant
	// containing the child. The recovery transaction rechecks all ownership and IPAM state.
	vpcIDs := make(map[uuid.UUID]bool)
	for _, child := range candidates {
		if missing[child.parent] {
			vpcIDs[child.vpc] = true
		}
	}
	page := cdbp.PageInput{Limit: new(cdbp.TotalLimit)}
	vpcs, _, err := cdbm.NewVpcDAO(mvp.dbSession).GetAll(ctx, nil, cdbm.VpcFilterInput{
		SiteIDs: []uuid.UUID{siteID}, SiteVpcIDs: slices.Collect(maps.Keys(vpcIDs)),
	}, page, nil)
	if err != nil || len(vpcs) == 0 {
		return nil, err
	}
	owners := make(map[uuid.UUID]uuid.UUID)
	tenants := make(map[uuid.UUID]bool)
	for _, vpc := range vpcs {
		id := *vpc.GetSiteID()
		if _, duplicate := owners[id]; duplicate {
			owners[id] = uuid.Nil
			continue
		}
		owners[id] = vpc.TenantID
		tenants[vpc.TenantID] = true
	}
	grants, _, err := cdbm.NewIPBlockDAO(mvp.dbSession).GetAll(ctx, nil, cdbm.IPBlockFilterInput{
		SiteIDs: []uuid.UUID{siteID}, TenantIDs: slices.Collect(maps.Keys(tenants)), Managed: new(true),
		Statuses: []string{cdbm.IPBlockStatusReady}, FullGrant: new(false),
	}, page, nil)
	if err != nil {
		return nil, err
	}
	requested := make(map[uuid.UUID]bool)
	for _, child := range candidates {
		if !missing[child.parent] || requested[child.parent] {
			continue
		}
		for _, grant := range grants {
			if *grant.TenantID == owners[child.vpc] && grant.ContainsPrefix(child.prefix) {
				requested[child.parent] = true
				break
			}
		}
	}
	if len(requested) == 0 {
		return nil, nil
	}
	tc, err := mvp.siteClientPool.GetClientByID(siteID)
	if err != nil {
		return nil, err
	}
	return lookupOperatorRoots(ctx, tc, requested)
}

const (
	operatorRootRPCTimeout      = 5 * time.Second
	operatorRootWorkflowTimeout = 4 * time.Second
	operatorRootActivityTimeout = 3 * time.Second
)

func lookupOperatorRoots(ctx context.Context, tc client.Client, requested map[uuid.UUID]bool) (map[uuid.UUID]netip.Prefix, error) {
	// Allow a full RPC each for Version and the first batch, while reserving time for database reconciliation.
	ctx, cancel := context.WithTimeout(ctx, 2*operatorRootRPCTimeout)
	defer cancel()
	var info corev1.BuildInfo
	err := readCoreForVpcPrefixRecovery(ctx, tc, corev1.Forge_Version_FullMethodName, &corev1.VersionRequest{DisplayConfig: true}, &info)
	if err != nil {
		return nil, fmt.Errorf("read Core max_find_by_ids for VPC Prefix recovery: %w", err)
	}
	limit := int(info.GetRuntimeConfig().GetMaxFindByIds())
	if limit == 0 {
		return nil, errors.New("configured Core max_find_by_ids must be greater than zero for VPC Prefix recovery")
	}

	roots := make(map[uuid.UUID]netip.Prefix)
	var lookupErr error
	deadline, _ := ctx.Deadline()
	for batch := range slices.Chunk(slices.Collect(maps.Keys(requested)), limit) {
		err = ctx.Err()
		if err != nil {
			return roots, errors.Join(lookupErr, err)
		}
		if time.Until(deadline) <= operatorRootWorkflowTimeout {
			return roots, errors.Join(lookupErr, context.DeadlineExceeded)
		}
		request := &corev1.SitePrefixesByIdsRequest{}
		batchIDs := make(map[uuid.UUID]bool, len(batch))
		for _, id := range batch {
			request.SitePrefixIds = append(request.SitePrefixIds, &corev1.SitePrefixId{Value: id.String()})
			batchIDs[id] = true
		}
		var parents corev1.SitePrefixList
		err = readCoreForVpcPrefixRecovery(ctx, tc, corev1.Forge_FindSitePrefixesByIds_FullMethodName, request, &parents)
		if err != nil {
			lookupErr = errors.Join(lookupErr, err)
			continue
		}
		maps.Copy(roots, verifiedOperatorRoots(batchIDs, parents.GetSitePrefixes()))
	}
	return roots, lookupErr
}

func readCoreForVpcPrefixRecovery(ctx context.Context, tc client.Client, method string, request, result proto.Message) error {
	payload, err := protojson.Marshal(request)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(ctx, operatorRootRPCTimeout)
	defer cancel()
	deadline, _ := ctx.Deadline()
	if time.Until(deadline) <= operatorRootWorkflowTimeout {
		return context.DeadlineExceeded
	}
	run, err := tc.ExecuteWorkflow(ctx, client.StartWorkflowOptions{
		ID: "core-grpc-" + path.Base(method) + "-" + uuid.NewString(), TaskQueue: queue.SiteTaskQueue,
		WorkflowExecutionTimeout: operatorRootWorkflowTimeout,
	}, grpcproxy.Core.WorkflowName, grpcproxy.Request{
		FullMethod: method, RequestJSON: payload, ActivityTimeout: operatorRootActivityTimeout,
	})
	if err != nil {
		return err
	}
	var response grpcproxy.Response
	err = run.Get(ctx, &response)
	if err != nil {
		return err
	}
	return (protojson.UnmarshalOptions{DiscardUnknown: true}).Unmarshal(response.ResponseJSON, result)
}

func verifiedOperatorRoots(requested map[uuid.UUID]bool, parents []*corev1.SitePrefix) map[uuid.UUID]netip.Prefix {
	roots := make(map[uuid.UUID]netip.Prefix)
	seen := make(map[uuid.UUID]bool)
	for _, root := range parents {
		id, err := uuid.Parse(root.GetId().GetValue())
		if err != nil || !requested[id] {
			continue
		}
		if seen[id] {
			// Conflicting records cannot establish the parent's authority.
			delete(roots, id)
			continue
		}
		seen[id] = true
		config := root.GetConfig()
		if root.GetStatus().GetAuthority() != corev1.SitePrefixAuthority_SITE_PREFIX_AUTHORITY_OPERATOR_MANAGED || config == nil || config.TenantOrganizationId != nil {
			continue
		}
		prefix, err := netip.ParsePrefix(config.Prefix)
		if err == nil && prefix == prefix.Masked() && !prefix.Addr().Is4In6() {
			roots[id] = prefix
		}
	}
	return roots
}

// createOrUpdateVpcPrefixFromSite creates a REST VPC Prefix from Site inventory, or undeletes
// a matching soft-deleted row (and resets Status from Site inventory on undelete).
// Returns nil when skipped or on failure.
func (mvp ManageVpcPrefix) createOrUpdateVpcPrefixFromSite(
	ctx context.Context,
	site *cdbm.Site,
	operatorRoots map[uuid.UUID]netip.Prefix,
	controllerVpcPrefix *corev1.VpcPrefix,
) *cdbm.VpcPrefix {
	logger := log.With().
		Str("Activity", "UpdateVpcPrefixesInDB").
		Str("Site ID", site.ID.String()).
		Str("VPC Prefix Controller ID", controllerVpcPrefix.GetId().GetValue()).
		Logger()

	// Get the controller VPC Prefix ID from the Site inventory
	controllerVpcPrefixID, err := uuid.Parse(controllerVpcPrefix.GetId().GetValue())
	if err != nil {
		logger.Warn().Msgf("unable to create VPC Prefix found on Site: failed to parse VPC Prefix Controller ID, not a valid UUID %s", controllerVpcPrefix.GetId().GetValue())
		return nil
	}

	// Get the reported VPC Prefix from the Site inventory
	reportedVpcPrefix := new(cdbm.VpcPrefix)
	reportedVpcPrefix.FromProto(controllerVpcPrefix)
	if reportedVpcPrefix.Name == "" {
		reportedVpcPrefix.Name = fmt.Sprintf("recovered-%s", controllerVpcPrefixID.String()[:8])
	}
	if reportedVpcPrefix.Prefix == "" {
		logger.Warn().Msg("unable to create VPC Prefix found on Site: VPC Prefix on Site is reporting empty Prefix")
		return nil
	}
	reportedPrefix, err := netip.ParsePrefix(reportedVpcPrefix.Prefix)
	if err != nil {
		logger.Warn().Msgf("unable to create VPC Prefix found on Site: failed to parse Prefix CIDR %s", reportedVpcPrefix.Prefix)
		return nil
	}
	// netip.ParsePrefix accepts host bits (e.g. 10.20.0.1/16). Reject those before any
	// IPAM mutation; otherwise the equal-length full-grant path can persist FullGrant
	// with no VpcPrefix when a later soft-skip commits the transaction.
	maskedPrefixCIDR := reportedPrefix.Masked().String()
	if reportedPrefix.String() != maskedPrefixCIDR {
		logger.Warn().Msgf("unable to create VPC Prefix found on Site: Prefix CIDR %s is not in canonical masked form %s", reportedVpcPrefix.Prefix, maskedPrefixCIDR)
		return nil
	}
	reportedVpcPrefix.Prefix = maskedPrefixCIDR
	if reportedVpcPrefix.VpcID == uuid.Nil {
		logger.Warn().Msg("unable to create VPC Prefix found on Site: VPC Prefix on Site is reporting empty VPC ID")
		return nil
	}
	parentVpcID := reportedVpcPrefix.VpcID

	// The grant reload must see any allocation deletion that committed after candidate selection.
	vpcPrefix, err := cdb.WithTxResultOpts(ctx, mvp.dbSession, &sql.TxOptions{Isolation: sql.LevelReadCommitted}, func(tx *cdb.Tx) (*cdbm.VpcPrefix, error) {
		vpcPrefixDAO := cdbm.NewVpcPrefixDAO(mvp.dbSession)
		vpcDAO := cdbm.NewVpcDAO(mvp.dbSession)
		sdDAO := cdbm.NewStatusDetailDAO(mvp.dbSession)

		// Parent VPC must already exist in REST; inventory VpcId is the site-facing VPC ID.
		vpcMatches, _, vpcErr := vpcDAO.GetAll(ctx, tx, cdbm.VpcFilterInput{
			SiteVpcIDs: []uuid.UUID{parentVpcID}, SiteIDs: []uuid.UUID{site.ID},
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if vpcErr != nil {
			return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to retrieve parent VPC by ID, DB error: %w", vpcErr)
		}
		if len(vpcMatches) == 0 {
			// Even if this happens, the VPC will be created based on the createOrUpdateVpcFromSite function in the vpc activity
			// so we are just returning nil and next inventory iteration VPC will be created in the vpc activity
			logger.Warn().Msgf("unable to create VPC Prefix found on Site: no VPC was found for ID: %s", parentVpcID)
			return nil, nil
		}
		if len(vpcMatches) > 1 {
			logger.Warn().Str("VPC ID", parentVpcID.String()).Msg("ambiguous Site VPC identity, deferring VPC Prefix recovery")
			return nil, nil
		}
		vpc := &vpcMatches[0]

		var parentID uuid.UUID
		parent := controllerVpcPrefix.GetSitePrefixId()
		if parent != nil {
			id, err := uuid.Parse(parent.GetValue())
			if err != nil || id == uuid.Nil {
				logger.Warn().Msg("invalid SitePrefix ID in VPC Prefix inventory")
				return nil, nil
			}
			parentID = id
			err = tx.AcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(id), false)
			if err != nil {
				return nil, fmt.Errorf("failed to lock SitePrefix for VPC Prefix recovery: %w", err)
			}
		}

		// Lookup by primary key globally (not scoped to site.ID). A same-UUID row under
		// another site would otherwise be invisible here and Create would unique-constraint
		// fail every inventory cycle.
		matches, _, reloadErr := vpcPrefixDAO.GetAll(ctx, tx, cdbm.VpcPrefixFilterInput{
			VpcPrefixIDs:   []uuid.UUID{reportedVpcPrefix.ID},
			IncludeDeleted: true,
		}, cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)}, nil)
		if reloadErr != nil {
			return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to retrieve VPC Prefix by controller ID, DB error: %w", reloadErr)
		}

		// Non-nil from here on means this inventory entry is an undelete, not a create.
		var existingVpcPrefix *cdbm.VpcPrefix
		if len(matches) > 0 {
			existingVpcPrefix = &matches[0]
		}

		// If the VPC Prefix was found in the DB, we need to check if it is valid
		if existingVpcPrefix != nil {
			if existingVpcPrefix.SiteID != site.ID {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: VPC Prefix ID already exists under a different Site for VPC Prefix %s", controllerVpcPrefixID)
				return nil, nil
			}
			if existingVpcPrefix.Deleted == nil {
				return existingVpcPrefix, nil
			}
			if existingVpcPrefix.VpcID != vpc.ID {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: VPC differs in REST cache and Site record for VPC Prefix %s", controllerVpcPrefixID)
				return nil, nil
			}
			if existingVpcPrefix.Org != vpc.Org || existingVpcPrefix.TenantID != vpc.TenantID {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: tenant organization differs in REST cache and Site record %s", vpc.Org)
				return nil, nil
			}
			// Clear restores the row as stored; do not acquire a Site CIDR that disagrees with
			// the cached Prefix/VpcID or DB and IPAM will permanently diverge.
			existingPrefix, parseErr := netip.ParsePrefix(existingVpcPrefix.Prefix)
			if parseErr != nil || existingPrefix.Masked().String() != reportedVpcPrefix.Prefix {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: prefix differs in REST cache and Site record for VPC Prefix %s", controllerVpcPrefixID)
				return nil, nil
			}
			// Deleted records when the delete happened, so a delete newer than the interval can
			// postdate this inventory. Undeleting then would revive a VPC Prefix the snapshot
			// never saw removed. Skip before the IPAM work below rather than after, so there is
			// no allocation to unwind. A later inventory undeletes it if the Site still reports it.
			if site.IsTimeWithinStaleInventoryThreshold(*existingVpcPrefix.Deleted) {
				logger.Info().Msgf("not undeleting VPC Prefix %s yet because it was deleted more recently than the inventory interval", controllerVpcPrefixID)
				return nil, nil
			}
		}

		ipBlockDAO := cdbm.NewIPBlockDAO(mvp.dbSession)
		var ipBlock *cdbm.IPBlock
		// Core can report an operator root even for a legacy provider allocation.
		// Only a tenant root is itself the child's REST allocation source.
		if parentID != uuid.Nil {
			roots, _, err := ipBlockDAO.GetAll(ctx, tx, cdbm.IPBlockFilterInput{
				SitePrefixIDs: []uuid.UUID{parentID}, SiteIDs: []uuid.UUID{site.ID},
			}, cdbp.PageInput{}, nil)
			if err != nil {
				return nil, fmt.Errorf("failed to resolve reported SitePrefix: %w", err)
			}
			switch {
			case len(roots) == 0:
				operator := operatorRoots[parentID]
				if !operator.Contains(reportedPrefix.Addr()) || operator.Bits() > reportedPrefix.Bits() {
					logger.Warn().Str("SitePrefix ID", parentID.String()).Msg("matching SitePrefix unavailable, deferring VPC Prefix recovery")
					return nil, nil
				}
			case len(roots) != 1 || !roots[0].ContainsPrefix(reportedPrefix):
				logger.Warn().Str("SitePrefix ID", parentID.String()).Msg("linked SitePrefix is ambiguous or does not contain the VPC Prefix")
				return nil, nil
			case !roots[0].Managed:
				root := &roots[0]
				storedParentDiffers := existingVpcPrefix != nil && (existingVpcPrefix.IPBlockID == nil || *existingVpcPrefix.IPBlockID != root.ID)
				if root.TenantID == nil || *root.TenantID != vpc.TenantID || storedParentDiffers {
					logger.Warn().Str("SitePrefix ID", parentID.String()).Msg("tenant SitePrefix ownership or stored parent differs from inventory")
					return nil, nil
				}
				ipBlock = root
			case roots[0].TenantID != nil:
				logger.Warn().Str("SitePrefix ID", parentID.String()).Msg("reported SitePrefix is not an operator root")
				return nil, nil
			}
		}
		if ipBlock == nil && existingVpcPrefix != nil {
			// Undelete must preserve the stored association. Re-selecting from all
			// containing blocks could strand the row when a more-specific block appears.
			if existingVpcPrefix.IPBlockID == nil {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: stored IP Block ID is missing for VPC Prefix %s", existingVpcPrefix.ID)
				return nil, nil
			}

			ipBlock, reloadErr = ipBlockDAO.GetByID(ctx, tx, *existingVpcPrefix.IPBlockID, nil)
			if reloadErr != nil {
				if errors.Is(reloadErr, cdb.ErrDoesNotExist) {
					logger.Warn().Msgf("unable to create VPC Prefix found on Site: stored IP Block %s was not found for VPC Prefix %s", existingVpcPrefix.IPBlockID, existingVpcPrefix.ID)
					return nil, nil
				}
				return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to retrieve stored IP Block, DB error: %w", reloadErr)
			}
			if !ipBlock.Managed {
				logger.Warn().Msg("stored tenant IP Block requires a matching SitePrefix in inventory")
				return nil, nil
			}
			if ipBlock.SiteID != site.ID {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: stored IP Block belongs to a different Site for VPC Prefix %s", existingVpcPrefix.ID)
				return nil, nil
			}
			if ipBlock.TenantID == nil || *ipBlock.TenantID != vpc.TenantID {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: stored IP Block belongs to a different Tenant for VPC Prefix %s", existingVpcPrefix.ID)
				return nil, nil
			}
			if !ipBlock.ContainsPrefix(reportedPrefix) {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: stored IP Block does not contain Prefix %s for VPC Prefix %s", reportedPrefix, existingVpcPrefix.ID)
				return nil, nil
			}
		} else if ipBlock == nil {
			// Site inventory does not report the REST IPBlock ID for a new VPC Prefix.
			// Find the most specific Ready tenant IP Block created through Allocation
			// that contains its prefix.
			filter := cdbm.IPBlockFilterInput{
				SiteIDs:  []uuid.UUID{site.ID},
				Statuses: []string{cdbm.IPBlockStatusReady},
			}
			filter.TenantAllocated(vpc.TenantID)
			ipBlocks, _, ipBlockErr := ipBlockDAO.GetAll(
				ctx,
				tx,
				filter,
				cdbp.PageInput{Limit: cwutil.GetPtr(cdbp.TotalLimit)},
				nil,
			)
			if ipBlockErr != nil {
				return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to retrieve IP Blocks, DB error: %w", ipBlockErr)
			}

			for i := range ipBlocks {
				candidateIPBlock := &ipBlocks[i]
				// A fully granted IPBlock is entirely owned by an existing VPC Prefix,
				// but the IPAM DB reports it as empty and its Status stays Ready.
				if candidateIPBlock.FullGrant || !candidateIPBlock.ContainsPrefix(reportedPrefix) {
					continue
				}
				if ipBlock == nil || candidateIPBlock.PrefixLength > ipBlock.PrefixLength {
					ipBlock = candidateIPBlock
				}
			}
			if ipBlock == nil {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: no containing IP Block was found for Prefix: %s", reportedPrefix)
				return nil, nil
			}
		}

		reportedPrefixLength := reportedPrefix.Bits()
		if ipBlock.Managed {
			// Claim the exact Site-reported CIDR in REST IPAM while holding the same
			// tenant/IPBlock lock used by the normal REST create path.
			lockErr := tx.AcquireAdvisoryLock(ctx, cdbm.TenantIPBlockLockID(vpc.TenantID, ipBlock.ID), false)
			if lockErr != nil {
				return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to acquire advisory lock on IP Block, DB error: %w", lockErr)
			}

			// Refresh FullGrant under the lock; the candidate scan above read it before the
			// lock, so a concurrent create may have flipped it since. Both IPAM helpers gate
			// on this flag, and a full grant acquires no child prefix, so the usage check in
			// CreateChildIpamEntryForIPBlock cannot catch a stale value.
			freshIPBlock, reloadIPBlockErr := cdbm.NewIPBlockDAO(mvp.dbSession).GetByID(ctx, tx, ipBlock.ID, nil)
			if errors.Is(reloadIPBlockErr, cdb.ErrDoesNotExist) {
				logger.Info().Str("IP Block ID", ipBlock.ID.String()).Msg("skipping VPC Prefix recovery after provider IP Block retirement")
				return nil, nil
			}
			if reloadIPBlockErr != nil {
				return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to reload IP Block under advisory lock, DB error: %w", reloadIPBlockErr)
			}
			ipBlock = freshIPBlock
			if ipBlock.Status != cdbm.IPBlockStatusReady {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: IP Block %s is no longer Ready", ipBlock.ID)
				return nil, nil
			}
			if ipBlock.FullGrant {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: IP Block %s was fully granted concurrently", ipBlock.ID)
				return nil, nil
			}

			// Allocation resizing can retain the block ID while changing its CIDR.
			if !ipBlock.ContainsPrefix(reportedPrefix) {
				logger.Warn().Msgf("unable to create VPC Prefix found on Site: IP Block %s no longer contains Prefix %s", ipBlock.ID, reportedPrefix)
				return nil, nil
			}

			ipamStorage := ipam.NewIpamStorage(mvp.dbSession.DB, tx.GetBunTx())

			// Soft-skips after IPAM mutation must return a non-nil error so WithTxResult
			// rolls back (e.g. FullGrant=true from CreateChildIpamEntryForIPBlock).
			var allocateErr error
			if ipBlock.PrefixLength == reportedPrefixLength {
				_, allocateErr = ipam.CreateChildIpamEntryForIPBlock(
					ctx, tx, mvp.dbSession, ipamStorage, ipBlock, reportedPrefixLength,
				)
			} else {
				_, allocateErr = ipam.AcquireSpecificChildIpamEntryForIPBlock(
					ctx, tx, mvp.dbSession, ipamStorage, ipBlock, reportedVpcPrefix.Prefix,
				)
			}
			if allocateErr != nil {
				return nil, fmt.Errorf(
					"unable to create VPC Prefix found on Site: failed to create IPAM entry for VPC Prefix: %w",
					allocateErr,
				)
			}
		}

		name := reportedVpcPrefix.Name
		if existingVpcPrefix != nil {
			name = existingVpcPrefix.Name
		}
		name, nameErr := lockRecoveryName(ctx, tx, vpcPrefixDAO, vpc.TenantID, site.ID, controllerVpcPrefixID, name)
		if nameErr != nil {
			return nil, fmt.Errorf("choose VPC Prefix recovery name: %w", nameErr)
		}

		// If the VPC Prefix was soft-deleted, undelete it
		// reuse the existing VPC Prefix ID and Status from the Site inventory to avoid creating a new VPC Prefix
		if existingVpcPrefix != nil {
			// Soft-deleted rows almost always carry Status=Deleting (set by the REST
			// delete path before soft-delete). Clear only nulls deleted; also reset
			// Status from Site inventory here. UpdateVpcPrefixesInDB skips refresh when
			// Status is Deleting and Site reports a non-terminal state (e.g. READY).
			restored, clearErr := vpcPrefixDAO.Clear(ctx, tx, cdbm.VpcPrefixClearInput{VpcPrefixID: existingVpcPrefix.ID, Deleted: true})
			if clearErr != nil {
				return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to clear soft-delete timestamp for VPC Prefix, DB error: %w", clearErr)
			}
			status, statusMessage := getControllerVpcPrefixStatus(controllerVpcPrefix.GetStatus())
			// This update changes the row's Updated time, so inventory leaves the row
			// alone for the stale inventory threshold. Replace the labels here, or the
			// ones from before the delete stay until then. Nil is not written by the
			// DAO, so an empty map clears them.
			labels := reportedVpcPrefix.Labels
			if labels == nil {
				labels = cdbm.Labels{}
			}
			updated, updateErr := vpcPrefixDAO.Update(ctx, tx, cdbm.VpcPrefixUpdateInput{
				VpcPrefixID: restored.ID,
				Name:        &name,
				Labels:      labels,
				Status:      &status,
			})
			if updateErr != nil {
				return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to update VPC Prefix status after undelete, DB error: %w", updateErr)
			}
			_, statusErr := sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{
				EntityID: updated.ID.String(), Status: status, Message: &statusMessage,
			})
			if statusErr != nil {
				return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to create Status Detail after undelete, DB error: %w", statusErr)
			}
			return updated, nil
		}

		// If the VPC Prefix was not soft-deleted, create a new VPC Prefix
		// use the controller VPC Prefix ID and Status from the Site inventory to avoid creating a new VPC Prefix
		status, message := cdbm.VpcPrefixStatusReady, "VPC Prefix was found on Site, Ready for use"
		if !ipBlock.Managed {
			status, message = getControllerVpcPrefixStatus(controllerVpcPrefix.GetStatus())
		}
		created, createErr := vpcPrefixDAO.Create(ctx, tx, cdbm.VpcPrefixCreateInput{
			VpcPrefixID:  &controllerVpcPrefixID,
			Name:         name,
			TenantOrg:    vpc.Org,
			SiteID:       site.ID,
			VpcID:        vpc.ID,
			TenantID:     vpc.TenantID,
			IpBlockID:    &ipBlock.ID,
			Labels:       reportedVpcPrefix.Labels,
			Prefix:       reportedVpcPrefix.Prefix,
			PrefixLength: reportedPrefixLength,
			Status:       status,
			CreatedBy:    vpc.CreatedBy,
		})
		if createErr != nil {
			return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to create VPC Prefix, DB error: %w", createErr)
		}
		_, statusErr := sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: created.ID.String(), Status: status, Message: &message,
		})
		if statusErr != nil {
			return nil, fmt.Errorf("unable to create VPC Prefix found on Site: failed to create Status Detail, DB error: %w", statusErr)
		}
		return created, nil
	})
	if err != nil {
		logger.Error().Err(err).Msg("failed to recover VPC Prefix from Site inventory")
		return nil
	}
	return vpcPrefix
}

// Prefer the original name. If it was taken while the prefix was absent,
// choose the first available recovery suffix from this tenant's active names.
func lockRecoveryName(ctx context.Context, tx *cdb.Tx, dao cdbm.VpcPrefixDAO, tenantID, siteID, prefixID uuid.UUID, original string) (string, error) {
	const maxNameBytes = 256
	withSuffix := func(suffix string) string {
		stem := original[:min(len(original), maxNameBytes-len(suffix))]
		return strings.ToValidUTF8(stem, "") + suffix
	}
	name := withSuffix("")
	available, err := reserveInventoryName(ctx, tx, dao, tenantID, siteID, name)
	if err != nil || available {
		return name, err
	}

	prefixes, _, err := dao.GetAll(ctx, tx, cdbm.VpcPrefixFilterInput{
		TenantIDs: []uuid.UUID{tenantID}, SiteIDs: []uuid.UUID{siteID},
	}, cdbp.PageInput{Limit: new(cdbp.TotalLimit)}, nil)
	if err != nil {
		return "", err
	}
	occupied := make(map[string]bool, len(prefixes))
	for _, prefix := range prefixes {
		occupied[prefix.Name] = true
	}
	short := "-recovered-" + prefixID.String()[:8]
	for attempt := 1; attempt <= len(occupied)+1; attempt++ {
		suffix := short
		if attempt > 1 {
			suffix = fmt.Sprintf("%s-%d", short, attempt)
		}
		name = withSuffix(suffix)
		if occupied[name] {
			continue
		}
		available, err = reserveInventoryName(ctx, tx, dao, tenantID, siteID, name)
		if err != nil || available {
			return name, err
		}
	}
	return "", fmt.Errorf("recovery names for VPC Prefix %s changed during inventory", prefixID)
}

func reserveInventoryName(ctx context.Context, tx *cdb.Tx, dao cdbm.VpcPrefixDAO, tenantID, siteID uuid.UUID, name string) (bool, error) {
	filter := cdbm.VpcPrefixFilterInput{TenantIDs: []uuid.UUID{tenantID}, SiteIDs: []uuid.UUID{siteID}, Names: []string{name}}
	page := cdbp.PageInput{Limit: new(1)}
	// A conflicting Core name can be reported on every inventory cycle.
	matches, _, err := dao.GetAll(ctx, tx, filter, page, nil)
	if err != nil || len(matches) != 0 {
		return false, err
	}
	err = tx.AcquireAdvisoryLock(ctx, cdbm.VpcPrefixNameLockID(tenantID, siteID, name), false)
	if err != nil {
		return false, err
	}
	matches, _, err = dao.GetAll(ctx, tx, filter, page, nil)
	return len(matches) == 0, err
}

// updateVpcPrefixMetadataFromSite copies the name and labels the Site reports
// into the REST row. Core is the source of truth for both, and the REST handlers
// already write to Core synchronously, so a difference means Core changed.
func (mvp ManageVpcPrefix) updateVpcPrefixMetadataFromSite(
	ctx context.Context,
	site *cdbm.Site,
	vpcPrefix *cdbm.VpcPrefix,
	controllerVpcPrefix *corev1.VpcPrefix,
) error {
	reportedVpcPrefix := new(cdbm.VpcPrefix)
	reportedVpcPrefix.FromProto(controllerVpcPrefix)

	nameChanged := reportedVpcPrefix.Name != "" && vpcPrefix.Name != reportedVpcPrefix.Name
	labelsChanged := !maps.Equal(vpcPrefix.Labels, reportedVpcPrefix.Labels)
	if !nameChanged && !labelsChanged {
		return nil
	}

	// A row written since the Site collected this inventory holds changes the
	// snapshot cannot know about, such as labels just cleared through the API.
	if site.IsTimeWithinStaleInventoryThreshold(vpcPrefix.Updated) {
		return nil
	}

	updated, err := cdb.WithTxResultOpts(ctx, mvp.dbSession, &sql.TxOptions{Isolation: sql.LevelReadCommitted}, func(tx *cdb.Tx) (*cdbm.VpcPrefix, error) {
		// Same lock as UpdateVpcPrefixHandler, so an API update cannot interleave.
		lockErr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(vpcPrefix.ID.String()), nil)
		if lockErr != nil {
			return nil, fmt.Errorf("failed to acquire VPC Prefix update lock: %w", lockErr)
		}

		vpcPrefixDAO := cdbm.NewVpcPrefixDAO(mvp.dbSession)
		locked, getErr := vpcPrefixDAO.GetByID(ctx, tx, vpcPrefix.ID, nil)
		if getErr != nil {
			return nil, fmt.Errorf("failed to retrieve VPC Prefix from DB: %w", getErr)
		}
		if !locked.Updated.Equal(vpcPrefix.Updated) {
			return nil, nil
		}

		input := cdbm.VpcPrefixUpdateInput{VpcPrefixID: locked.ID}
		if labelsChanged {
			// Nil is not written by the DAO, so an empty map clears the labels.
			input.Labels = reportedVpcPrefix.Labels
			if input.Labels == nil {
				input.Labels = cdbm.Labels{}
			}
		}
		if nameChanged {
			available, nameErr := reserveInventoryName(ctx, tx, vpcPrefixDAO, locked.TenantID, locked.SiteID, reportedVpcPrefix.Name)
			if nameErr != nil {
				return nil, fmt.Errorf("failed to retrieve VPC Prefix by name, DB error: %w", nameErr)
			}
			// REST keeps names unique for the Tenant on the Site and Core does not,
			// so a name another VPC Prefix already uses is not copied.
			if available {
				input.Name = &reportedVpcPrefix.Name
			}
		}
		if input.Name == nil && input.Labels == nil {
			return nil, nil
		}

		return vpcPrefixDAO.Update(ctx, tx, input)
	})
	if err != nil {
		return err
	}
	if updated != nil {
		*vpcPrefix = *updated
	}
	return nil
}

// getControllerVpcPrefixStatus maps Controller VPC Prefix tenant state into REST status and status-detail text.
func getControllerVpcPrefixStatus(status *corev1.VpcPrefixStatus) (string, string) {
	// Older Controller builds did not report status; inventory presence meant ready.
	if status == nil {
		return cdbm.VpcPrefixStatusReady, "VPC Prefix is ready for use"
	}

	switch status.GetTenantState() {
	case corev1.TenantState_PROVISIONING:
		return cdbm.VpcPrefixStatusProvisioning, "VPC Prefix is being provisioned on Site"
	case corev1.TenantState_READY:
		return cdbm.VpcPrefixStatusReady, "VPC Prefix is ready for use"
	case corev1.TenantState_CONFIGURING:
		return cdbm.VpcPrefixStatusProvisioning, "VPC Prefix is being configured on Site"
	case corev1.TenantState_TERMINATING:
		return cdbm.VpcPrefixStatusDeleting, "VPC Prefix is being deleted on Site"
	case corev1.TenantState_TERMINATED:
		// A terminated prefix that the Site still lists in inventory is not gone yet;
		// the row is removed once inventory omits it, so it stays Deleting until then.
		return cdbm.VpcPrefixStatusDeleting, "VPC Prefix is deleted on Site, pending removal from inventory"
	case corev1.TenantState_FAILED:
		return cdbm.VpcPrefixStatusError, "VPC Prefix is in error state"
	default:
		return cdbm.VpcPrefixStatusError, "VPC Prefix status is unknown"
	}
}

// deleteVpcPrefixFromDB releases a VPC Prefix in Deleting or legacy Deleted status under its allocation lock.
// The caller owns the transaction. An obsolete snapshot does not release a replacement claim.
func (mvp ManageVpcPrefix) deleteVpcPrefixFromDB(ctx context.Context, tx *cdb.Tx, vpcPrefix *cdbm.VpcPrefix, logger zerolog.Logger) error {
	if vpcPrefix.IPBlockID == nil {
		return fmt.Errorf("VPC Prefix %s has no persisted parent IP Block ID", vpcPrefix.ID)
	}
	blocks := cdbm.NewIPBlockDAO(mvp.dbSession)
	filter := cdbm.IPBlockFilterInput{TenantIDs: []uuid.UUID{vpcPrefix.TenantID}, IncludeDeleted: true}
	parent, err := blocks.GetOne(ctx, tx, *vpcPrefix.IPBlockID, filter, nil)
	if err != nil {
		return fmt.Errorf("identify VPC Prefix parent: %w", err)
	}
	lockID, err := parent.VpcPrefixLockID()
	if err != nil {
		return err
	}
	err = tx.AcquireAdvisoryLock(ctx, lockID, false)
	if err != nil {
		return err
	}

	// Another absence snapshot may already have released this CIDR for reuse.
	vpcPrefixDAO := cdbm.NewVpcPrefixDAO(mvp.dbSession)
	current, err := vpcPrefixDAO.GetByID(ctx, tx, vpcPrefix.ID, nil)
	if errors.Is(err, cdb.ErrDoesNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	// A restored row can be Deleting again while an older sweep still holds its snapshot.
	if !current.Updated.Equal(vpcPrefix.Updated) {
		return nil
	}
	if current.Status != cdbm.VpcPrefixStatusDeleting && current.Status != cdbm.VpcPrefixStatusDeleted {
		return nil
	}

	if current.TenantID != vpcPrefix.TenantID || current.IPBlockID == nil || *current.IPBlockID != *vpcPrefix.IPBlockID {
		return errors.New("VPC Prefix allocation changed before cleanup")
	}

	parent, err = blocks.GetOne(ctx, tx, *current.IPBlockID, filter, nil)
	if err != nil {
		return fmt.Errorf("failed to retrieve parent IP Block for VPC Prefix cleanup: %w", err)
	}
	switch {
	case parent.Managed && parent.Deleted == nil:
		ipamStorage := ipam.NewIpamStorage(mvp.dbSession.DB, tx.GetBunTx())
		err = ipam.DeleteChildIpamEntryFromCidr(ctx, tx, mvp.dbSession, ipamStorage, parent, current.Prefix)
		if err != nil {
			return fmt.Errorf("failed to release VPC Prefix IPAM reservation: %w", err)
		}
	case parent.Managed:
		err = mvp.recordRetiredProviderReservation(ctx, tx, parent, current, logger)
		if err != nil {
			return err
		}
	}

	// Soft-delete VPC Prefix
	err = vpcPrefixDAO.Delete(ctx, tx, vpcPrefix.ID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to delete VPC Prefix from DB")
		return err
	}

	return nil
}

func (mvp ManageVpcPrefix) recordRetiredProviderReservation(ctx context.Context, tx *cdb.Tx, parent *cdbm.IPBlock, child *cdbm.VpcPrefix, logger zerolog.Logger) error {
	parentCIDR := ipam.GetCidrForIPBlock(ctx, parent.Prefix, parent.PrefixLength)
	if child.Prefix == parentCIDR {
		// A full grant used only the retired block's FullGrant flag.
		return nil
	}
	namespace := ipam.GetIpamNamespaceForIPBlock(ctx, parent.RoutingType, parent.InfrastructureProviderID.String(), parent.SiteID.String())
	storage := ipam.NewIpamStorage(mvp.dbSession.DB, tx.GetBunTx())
	reservation, err := storage.ReadPrefix(ctx, child.Prefix, namespace)
	if errors.Is(err, sql.ErrNoRows) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("read VPC Prefix reservation for retired provider IP Block %s: %w", parent.ID, err)
	}
	if reservation.ParentCidr != parentCIDR {
		return nil
	}
	// Legacy IPAM entries identify the parent CIDR but cannot distinguish a later grant of that range.
	message := fmt.Sprintf("IPAM reservation %s in namespace %s was retained after provider IP Block %s was deleted. Verify its owner before releasing it.", child.Prefix, namespace, parent.ID)
	_, err = cdbm.NewStatusDetailDAO(mvp.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
		EntityID: child.ID.String(), Status: cdbm.VpcPrefixStatusDeleted, Message: &message,
	})
	if err != nil {
		return fmt.Errorf("record retained VPC Prefix reservation: %w", err)
	}
	logger.Warn().Str("IP Block ID", parent.ID.String()).Str("CIDR", child.Prefix).Str("IPAM Namespace", namespace).Msg("IPAM reservation needs operator reconciliation")
	return nil
}

// updateVpcPrefixStatusInDB preserves an accepted deletion if the API started
// it after the inventory activity read the child.
func (mvp ManageVpcPrefix) updateVpcPrefixStatusInDB(ctx context.Context, prefix *cdbm.VpcPrefix, status, message string) error {
	return cdb.WithTx(ctx, mvp.dbSession, func(tx *cdb.Tx) error {
		dao := cdbm.NewVpcPrefixDAO(mvp.dbSession)
		updated, err := dao.UpdateStatusByIDIfCurrent(ctx, tx, prefix.ID, prefix.Status, status)
		if err != nil {
			return err
		}
		if !updated {
			current, err := dao.GetByID(ctx, tx, prefix.ID, nil)
			if errors.Is(err, cdb.ErrDoesNotExist) {
				return nil
			}
			if err != nil {
				return err
			}
			switch current.Status {
			case status, cdbm.VpcPrefixStatusDeleting, cdbm.VpcPrefixStatusDeleted:
				return nil
			default:
				log.Info().
					Str("Site ID", prefix.SiteID.String()).
					Str("VPC Prefix ID", prefix.ID.String()).
					Str("Current Status", current.Status).
					Str("Inventory Status", status).
					Msg("deferring stale VPC Prefix status observation")
				return nil
			}
		}
		_, err = cdbm.NewStatusDetailDAO(mvp.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: prefix.ID.String(), Status: status, Message: &message})
		return err
	})
}

// NewManageVpcPrefix returns a new ManageVpcPrefix activity
func NewManageVpcPrefix(dbSession *cdb.Session, siteClientPool *sc.ClientPool) ManageVpcPrefix {
	return ManageVpcPrefix{
		dbSession:      dbSession,
		siteClientPool: siteClientPool,
	}
}
