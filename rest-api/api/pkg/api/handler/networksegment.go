// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"slices"
	"sort"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	tclient "go.temporal.io/sdk/client"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

const (
	networkSegmentOrderByFieldID = "id"
	networkSegmentOrderByIDAsc   = "ID_ASC"
	networkSegmentOrderByIDDesc  = "ID_DESC"
)

// GetAllNetworkSegmentHandler lists network segments for a Site via Core.
type GetAllNetworkSegmentHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewGetAllNetworkSegmentHandler returns a handler for listing network segments.
func NewGetAllNetworkSegmentHandler(dbSession *cdb.Session, scp *sc.ClientPool, cfg *config.Config) GetAllNetworkSegmentHandler {
	return GetAllNetworkSegmentHandler{
		dbSession: dbSession,
		scp:       scp,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Retrieve all Network Segments
// @Description Retrieve Admin, Underlay and HostInband network segments of a Site, optionally filtered by type, ordered by segment ID.
// @Tags network-segment
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of Site"
// @Param type query string false "Segment type" Enums(Admin, Underlay, HostInband)
// @Param pageNumber query integer false "Page number of results returned"
// @Param pageSize query integer false "Number of results per page"
// @Param orderBy query string false "Segment ID ordering" Enums(ID_ASC, ID_DESC) default(ID_ASC)
// @Success 200 {array} model.APINetworkSegment
// @Router /v2/org/{org}/nico/network-segment [get]
func (h GetAllNetworkSegmentHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("NetworkSegment", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	apiRequest := model.APINetworkSegmentGetAllRequest{}
	err := common.ValidateKnownQueryParams(c.QueryParams(), apiRequest, pagination.PageRequest{})
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}
	err = c.Bind(&apiRequest)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data", nil)
	}
	err = apiRequest.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, err.Error(), nil)
	}

	pageRequest := pagination.PageRequest{}
	err = c.Bind(&pageRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding pagination request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request pagination data", nil)
	}
	if pageRequest.OrderByStr == nil {
		pageRequest.OrderByStr = cutil.GetPtr(networkSegmentOrderByIDAsc)
	}
	err = pageRequest.Validate([]string{networkSegmentOrderByFieldID})
	if err != nil {
		logger.Warn().Err(err).Msg("error validating pagination request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to validate pagination request data", err)
	}

	site, apiErr := common.AuthorizeProviderSite(common.AuthorizeProviderSiteForCoreInput{
		Ctx:       ctx,
		Logger:    logger,
		DBSession: h.dbSession,
		SCP:       h.scp,
		Org:       org,
		User:      dbUser,
		SiteID:    apiRequest.SiteID,
	})
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}
	stc, apiErr := common.GetRegisteredSiteClient(logger, h.scp, site)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}
	siteID := site.ID.String()

	// All Core calls and the VPC lookup share one budget, so their total stays
	// inside the server's write timeout.
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()

	var ids corev1.NetworkSegmentIdList
	apiErr = common.ExecuteCoreGRPC(
		ctx,
		stc,
		corev1.Forge_FindNetworkSegmentIds_FullMethodName,
		apiRequest.ToProto(),
		&ids,
		siteID,
	)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve network segment IDs from Site")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	allIDs := make([]string, 0, len(ids.GetNetworkSegmentsIds()))
	for _, id := range ids.GetNetworkSegmentsIds() {
		allIDs = append(allIDs, id.GetValue())
	}
	if *pageRequest.OrderByStr == networkSegmentOrderByIDDesc {
		sort.Sort(sort.Reverse(sort.StringSlice(allIDs)))
	} else {
		sort.Strings(allIDs)
	}
	total := len(allIDs)

	// A page is at most pagination.MaxPageSize IDs, within Core's default ID limit.
	start := min(*pageRequest.Offset, total)
	end := min(start+*pageRequest.Limit, total)
	pageIDs := allIDs[start:end]

	apiSegments, apiErr := findNetworkSegmentPage(ctx, stc, siteID, pageIDs, apiRequest.SegmentTypes())
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to retrieve network segments from Site")
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}

	err = useRESTVpcIDs(ctx, h.dbSession, site.ID, apiSegments)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving VPCs of network segments from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve VPCs of Network Segments", nil)
	}

	pageResponse := pagination.NewPageResponse(*pageRequest.PageNumber, *pageRequest.PageSize, total, pageRequest.OrderByStr)
	pageHeader, err := json.Marshal(pageResponse)
	if err != nil {
		logger.Error().Err(err).Msg("error marshaling pagination response")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to generate pagination response header", nil)
	}
	c.Response().Header().Set(pagination.ResponseHeaderName, string(pageHeader))

	logger.Info().
		Str("siteID", siteID).
		Int("total", total).
		Int("returned", len(apiSegments)).
		Msg("finishing API handler")
	return c.JSON(http.StatusOK, apiSegments)
}

// CreateOrUpdateVPCNetworkSegmentHandler binds a HostInband network segment to a FLAT VPC via Core.
type CreateOrUpdateVPCNetworkSegmentHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewCreateOrUpdateVPCNetworkSegmentHandler returns a handler for binding a network segment to a VPC.
func NewCreateOrUpdateVPCNetworkSegmentHandler(dbSession *cdb.Session, scp *sc.ClientPool, cfg *config.Config) CreateOrUpdateVPCNetworkSegmentHandler {
	return CreateOrUpdateVPCNetworkSegmentHandler{
		dbSession: dbSession,
		scp:       scp,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Bind a Network Segment to a VPC
// @Description Bind a HostInband network segment to a FLAT VPC. Binding a segment already bound to the same VPC succeeds without changes.
// @Tags network-segment
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param vpcId path string true "ID of VPC"
// @Param networkSegmentId path string true "ID of Network Segment"
// @Success 200 {object} model.APINetworkSegment
// @Router /v2/org/{org}/nico/vpc/{vpcId}/network-segment/{networkSegmentId} [put]
func (h CreateOrUpdateVPCNetworkSegmentHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("NetworkSegment", "CreateOrUpdate", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	vpcID, err := uuid.Parse(c.Param("id"))
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid VPC ID in URL", nil)
	}
	segmentID, err := uuid.Parse(c.Param("networkSegmentId"))
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Network Segment ID in URL", nil)
	}

	provider, apiErr := common.IsProvider(ctx, logger, h.dbSession, org, dbUser, false)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}

	vpc, err := cdbm.NewVpcDAO(h.dbSession).GetByID(ctx, nil, vpcID, []string{cdbm.SiteRelationName})
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not find VPC with specified ID", nil)
		}
		logger.Error().Err(err).Msg("error retrieving VPC from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve VPC", nil)
	}
	if vpc.Site == nil || vpc.Site.InfrastructureProviderID != provider.ID {
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "VPC specified in request doesn't belong to current org's Provider", nil)
	}

	if vpc.NetworkVirtualizationType == nil || *vpc.NetworkVirtualizationType != cdbm.VpcFlat {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Network segments can only be bound to a VPC with network virtualization type `FLAT`", nil)
	}

	stc, apiErr := common.GetRegisteredSiteClient(logger, h.scp, vpc.Site)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, apiErr.Data)
	}
	siteID := vpc.SiteID.String()

	var segment corev1.NetworkSegment
	apiErr = common.ExecuteCoreGRPC(
		ctx,
		stc,
		corev1.Forge_AttachNetworkSegmentToVpc_FullMethodName,
		&corev1.AttachNetworkSegmentToVpcRequest{
			NetworkSegmentId: &corev1.NetworkSegmentId{Value: segmentID.String()},
			VpcId:            &corev1.VpcId{Value: vpc.GetSiteID().String()},
			AllowReplace:     false,
		},
		&segment,
		siteID,
	)
	if apiErr != nil {
		logAPIError(logger, apiErr, "failed to attach network segment to VPC")
		code := apiErr.Code
		if code == http.StatusPreconditionFailed {
			// Core's FailedPrecondition means the segment is bound to another VPC.
			code = http.StatusConflict
		}
		return cutil.NewAPIErrorResponse(c, code, apiErr.Message, nil)
	}

	logger.Info().
		Str("siteID", siteID).
		Str("vpcID", vpcID.String()).
		Str("networkSegmentID", segmentID.String()).
		Msg("finishing API handler")
	// Core reports its own VPC ID, which can differ from the REST ID of older VPCs.
	apiSegment := model.NewAPINetworkSegment(&segment)
	apiSegment.VpcID = cutil.GetPtr(vpc.ID.String())
	return c.JSON(http.StatusOK, apiSegment)
}

// findNetworkSegmentPage reads the segments of one page in the order of pageIDs.
// Segments of other types are dropped: a site agent or Core older than the type
// filter loses it and returns every type, and Tenant segments must never be
// listed. On such a Site the total counts every type and a page can come back
// short, until the site agent and Core are upgraded.
func findNetworkSegmentPage(ctx context.Context, stc tclient.Client, siteID string, pageIDs []string, types []corev1.NetworkSegmentType) ([]*model.APINetworkSegment, *cutil.APIError) {
	apiSegments := []*model.APINetworkSegment{}
	if len(pageIDs) == 0 {
		return apiSegments, nil
	}

	request := &corev1.NetworkSegmentsByIdsRequest{}
	for _, id := range pageIDs {
		request.NetworkSegmentsIds = append(request.NetworkSegmentsIds, &corev1.NetworkSegmentId{Value: id})
	}
	var segmentList corev1.NetworkSegmentList
	apiErr := common.ExecuteCoreGRPC(
		ctx,
		stc,
		corev1.Forge_FindNetworkSegmentsByIds_FullMethodName,
		request,
		&segmentList,
		siteID,
	)
	if apiErr != nil {
		return nil, apiErr
	}

	segmentsByID := make(map[string]*corev1.NetworkSegment, len(segmentList.GetNetworkSegments()))
	for _, segment := range segmentList.GetNetworkSegments() {
		if !slices.Contains(types, segment.GetConfig().GetSegmentType()) {
			continue
		}
		segmentsByID[segment.GetId().GetValue()] = segment
	}
	for _, id := range pageIDs {
		segment, ok := segmentsByID[id]
		if ok {
			apiSegments = append(apiSegments, model.NewAPINetworkSegment(segment))
		}
	}
	return apiSegments, nil
}

// useRESTVpcIDs replaces the Core VPC IDs of segments with REST VPC IDs. Older
// VPCs store a different Core ID in ControllerVpcID; every other VPC uses the
// same ID in both, so IDs without a match stay unchanged.
func useRESTVpcIDs(ctx context.Context, dbSession *cdb.Session, siteID uuid.UUID, segments []*model.APINetworkSegment) error {
	coreIDs := []uuid.UUID{}
	for _, segment := range segments {
		if segment.VpcID == nil {
			continue
		}
		coreID, err := uuid.Parse(*segment.VpcID)
		if err != nil {
			continue
		}
		coreIDs = append(coreIDs, coreID)
	}
	if len(coreIDs) == 0 {
		return nil
	}

	vpcs, _, err := cdbm.NewVpcDAO(dbSession).GetAll(ctx, nil,
		cdbm.VpcFilterInput{SiteIDs: []uuid.UUID{siteID}, ControllerVpcIDs: coreIDs},
		paginator.PageInput{Limit: cutil.GetPtr(paginator.TotalLimit)}, nil)
	if err != nil {
		return err
	}

	restIDs := make(map[string]string, len(vpcs))
	for _, vpc := range vpcs {
		restIDs[vpc.GetSiteID().String()] = vpc.ID.String()
	}
	for _, segment := range segments {
		if segment.VpcID == nil {
			continue
		}
		restID, ok := restIDs[*segment.VpcID]
		if ok {
			segment.VpcID = &restID
		}
	}
	return nil
}
