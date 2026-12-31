// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/netip"
	"slices"
	"strconv"
	"strings"

	"github.com/rs/zerolog"
	"go.opentelemetry.io/otel/attribute"
	temporalEnums "go.temporal.io/api/enums/v1"
	temporalClient "go.temporal.io/sdk/client"
	tp "go.temporal.io/sdk/temporal"

	mapset "github.com/deckarep/golang-set/v2"
	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/google/uuid"

	"github.com/labstack/echo/v4"

	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	cipam "github.com/NVIDIA/infra-controller/rest-api/ipam"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/middleware"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

const (
	tenantIPBlockAcceptedMessage     = "Core accepted tenant IP Block mutation; waiting for inventory"
	tenantIPBlockLockConflictMessage = "Site or IP Block is being modified; retry the request"
)

// ~~~~~ Create Handler ~~~~~ //

// CreateIPBlockHandler is the API Handler for creating new IPBlock
type CreateIPBlockHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	sc        *sc.ClientPool
	cfg       *config.Config
}

// NewCreateIPBlockHandler initializes and returns a new handler for creating IPBlock
func NewCreateIPBlockHandler(dbSession *cdb.Session, tc temporalClient.Client, scp *sc.ClientPool, cfg *config.Config) CreateIPBlockHandler {
	return CreateIPBlockHandler{
		dbSession: dbSession,
		tc:        tc,
		sc:        scp,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Create a IPBlock
// @Description Create a IPBlock
// @Tags IPBlock
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param message body model.APIIPBlockCreateRequest true "IPBlock creation request"
// @Success 201 {object} model.APIIPBlock
// @Router /v2/org/{org}/nico/ipblock [post]
func (cipbh CreateIPBlockHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("IPBlock", "Create", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	ip, tenant, apiErr := common.IsProviderOrTenant(ctx, logger, cipbh.dbSession, org, dbUser, false, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	if ip == nil {
		return cipbh.handleTenantRequest(c, ctx, logger, tenant, dbUser)
	}

	// Validate request
	// Bind request data to API model
	apiRequest := model.APIIPBlockCreateRequest{}
	err := c.Bind(&apiRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}

	// Validate request attributes
	verr := apiRequest.Validate()
	if verr != nil {
		logger.Warn().Err(verr).Msg("error validating IP Block creation request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating IP Block creation request data", verr)
	}

	// Validate the site for which this IPBlock is being created
	site, err := common.GetSiteFromIDString(ctx, nil, apiRequest.SiteID, cipbh.dbSession)
	if err != nil {
		logger.Warn().Str("siteId", apiRequest.SiteID).Err(err).Msg("error getting site from request")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error retrieving Site in request", nil)
	}
	// verify site's infrastructure provider matches org's infrastructure provider
	if site.InfrastructureProviderID != ip.ID {
		logger.Warn().Msg("site infrastructure provider does not match org's infrastructure provider")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site Infrastructure Provider does not match Org", nil)
	}

	ipbDAO := cdbm.NewIPBlockDAO(cipbh.dbSession)

	var ipb *cdbm.IPBlock
	var ssd *cdbm.StatusDetail
	err = cdb.WithTx(ctx, cipbh.dbSession, func(tx *cdb.Tx) error {
		// SitePrefix inventory and IP Block creation share this lock. Every routing
		// type takes it, since the overlap check below spans routing types. Run
		// uniqueness checks after successful acquisition so a retried loser sees
		// the root that committed first.
		derr := tx.TryAcquireAdvisoryLock(
			ctx,
			cdbm.SiteFabricIPBlockLockID(site.InfrastructureProviderID, site.ID),
			nil,
		)
		if derr != nil {
			if errors.Is(derr, cdb.ErrXactAdvisoryLockFailed) {
				logger.Warn().Err(derr).Msg("Site fabric IP Block lock is held by another writer")
				return cutil.NewAPIError(http.StatusConflict, "Site fabric IP Blocks are being updated; retry the request", nil)
			}
			logger.Error().Err(derr).Msg("failed to acquire Site fabric IP Block lock")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create IP Block", nil)
		}

		ipbs, total, derr := ipbDAO.GetAll(
			ctx,
			tx,
			cdbm.IPBlockFilterInput{
				SiteIDs:                   []uuid.UUID{site.ID},
				InfrastructureProviderIDs: []uuid.UUID{ip.ID},
				Names:                     []string{apiRequest.Name},
				ExcludeDerived:            true,
			},
			cdbp.PageInput{},
			nil,
		)
		if derr != nil {
			logger.Error().Err(derr).Msg("db error checking for name uniqueness of ip block")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create IPBlock due to db error", nil)
		}
		if total > 0 {
			logger.Warn().Str("providerId", ip.ID.String()).Str("name", apiRequest.Name).Msg("ip block with same name already exists")
			return cutil.NewAPIError(http.StatusConflict, fmt.Sprintf("IPBlock with name: %s for Site: %s already exists for provider", apiRequest.Name, apiRequest.SiteID), validation.Errors{
				"id": errors.New(ipbs[0].ID.String()),
			})
		}

		// IPAM only checks overlaps within the namespace of one routing type, so
		// compare the range with every root IP Block of the Site.
		requestedPrefix, derr := netip.ParsePrefix(ipam.GetCidrForIPBlock(ctx, apiRequest.Prefix, apiRequest.PrefixLength))
		if derr != nil {
			logger.Warn().Err(derr).Msg("error parsing IP Block prefix in request")
			return cutil.NewAPIError(http.StatusBadRequest, "Invalid prefix or prefix length in request", nil)
		}
		requestedPrefix = requestedPrefix.Masked()

		ipbs, _, derr = ipbDAO.GetAll(
			ctx,
			tx,
			cdbm.IPBlockFilterInput{
				SiteIDs:                   []uuid.UUID{site.ID},
				InfrastructureProviderIDs: []uuid.UUID{ip.ID},
				ExcludeDerived:            true,
			},
			cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)},
			nil,
		)
		if derr != nil {
			logger.Error().Err(derr).Msg("db error retrieving root ip blocks for site")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create IPBlock due to db error", nil)
		}
		rootPrefixes := make([]netip.Prefix, 0, len(ipbs))
		for _, rootIPBlock := range ipbs {
			rootPrefix, perr := netip.ParsePrefix(ipam.GetCidrForIPBlock(ctx, rootIPBlock.Prefix, rootIPBlock.PrefixLength))
			if perr != nil {
				logger.Error().Err(perr).Str("ipBlockId", rootIPBlock.ID.String()).Msg("failed to parse root IP Block prefix")
				return cutil.NewAPIError(http.StatusInternalServerError, "Could not parse existing IP Block prefix", nil)
			}
			rootPrefixes = append(rootPrefixes, rootPrefix.Masked())
		}

		match := slices.Index(rootPrefixes, requestedPrefix)
		if match >= 0 {
			logger.Warn().Str("providerId", ip.ID.String()).Str("prefix", apiRequest.Prefix).Int("prefix_length", apiRequest.PrefixLength).Msg("ip block with same prefix and prefix_length already exists")
			return cutil.NewAPIError(http.StatusConflict, fmt.Sprintf("IPBlock with prefix: %s and prefix_length: %d for Site: %s already exists for provider", apiRequest.Prefix, apiRequest.PrefixLength, apiRequest.SiteID), validation.Errors{
				"id": errors.New(ipbs[match].ID.String()),
			})
		}
		match = slices.IndexFunc(rootPrefixes, requestedPrefix.Overlaps)
		if match >= 0 {
			logger.Warn().Str("providerId", ip.ID.String()).Str("prefix", apiRequest.Prefix).Int("prefix_length", apiRequest.PrefixLength).Str("overlappingIpBlockId", ipbs[match].ID.String()).Msg("ip block overlaps an existing root ip block")
			return cutil.NewAPIError(http.StatusConflict, fmt.Sprintf("IPBlock with prefix: %s and prefix_length: %d for Site: %s overlaps %s IPBlock with prefix: %s and prefix_length: %d", apiRequest.Prefix, apiRequest.PrefixLength, apiRequest.SiteID, ipbs[match].RoutingType, ipbs[match].Prefix, ipbs[match].PrefixLength), validation.Errors{
				"id": errors.New(ipbs[match].ID.String()),
			})
		}

		ipamStorage := ipam.NewIpamStorage(cipbh.dbSession.DB, tx.GetBunTx())
		// Create the prefix in IPAM
		prefix, derr := ipam.CreateIpamEntryForIPBlock(ctx, ipamStorage, apiRequest.Prefix, apiRequest.PrefixLength, apiRequest.RoutingType, ip.ID.String(), site.ID.String())
		if derr != nil {
			logger.Warn().Err(derr).Msg("error creating ipam prefix")
			return cutil.NewAPIError(http.StatusConflict, fmt.Sprintf("Could not create IPAM entry for IPBlock. Details: %s", derr.Error()), nil)
		}
		logger.Info().Str("namespace", prefix.Namespace).Str("prefix", prefix.String()).Msg("created prefix in ipam")

		// Create the db record for IPBlock
		ipb, derr = ipbDAO.Create(
			ctx,
			tx,
			cdbm.IPBlockCreateInput{
				Name:                     apiRequest.Name,
				Description:              apiRequest.Description,
				Labels:                   apiRequest.Labels,
				SiteID:                   site.ID,
				InfrastructureProviderID: ip.ID,
				RoutingType:              apiRequest.RoutingType,
				Prefix:                   apiRequest.Prefix,
				PrefixLength:             apiRequest.PrefixLength,
				ProtocolVersion:          apiRequest.ProtocolVersion,
				Status:                   cdbm.IPBlockStatusReady,
				CreatedBy:                &dbUser.ID,
			},
		)
		if derr != nil {
			logger.Error().Err(derr).Msg("error creating IPBlock in DB")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create ip block", nil)
		}

		// Create a status detail record for the IPBlock
		sdDAO := cdbm.NewStatusDetailDAO(cipbh.dbSession)
		var serr error
		ssd, serr = sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: ipb.ID.String(), Status: *cutil.GetPtr(cdbm.IPBlockStatusReady), Message: cutil.GetPtr("IP Block is ready for use")})
		if serr != nil {
			logger.Error().Err(serr).Msg("error creating Status Detail DB entry")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create Status Detail for IPBlock", nil)
		}
		if ssd == nil {
			logger.Error().Msg("Status Detail DB entry not returned from Create")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to get new Status Detail for IPBlock", nil)
		}
		return nil
	})
	if err != nil {
		return common.HandleTxError(c, logger, err, "Failed to create IPBlock due to DB transaction error")
	}

	// Create response
	apiInstance := model.NewAPIIPBlock(ipb, []cdbm.StatusDetail{*ssd}, nil)
	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusCreated, apiInstance)
}

func (h CreateIPBlockHandler) handleTenantRequest(c echo.Context, ctx context.Context, logger zerolog.Logger, tenant *cdbm.Tenant, user *cdbm.User) error {
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()
	var request model.APITenantIPBlockCreateRequest
	err := c.Bind(&request)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = request.ValidateTenant()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating IP Block creation request data", err)
	}
	site, err := getTenantIPBlockSite(ctx, logger, h.dbSession, nil, uuid.MustParse(request.SiteID), tenant, true)
	if err != nil {
		return handleTenantIPBlockTxError(c, ctx, logger, err)
	}
	if site.Config == nil || !site.Config.TenantSitePrefix {
		return cutil.NewAPIErrorResponse(c, http.StatusPreconditionFailed, "Tenant-created IP Blocks are disabled for this Site", nil)
	}
	stc, apiErr := common.GetRegisteredSiteClient(logger, h.sc, site)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	err = middleware.EnsurePrivilegedTenantSites(ctx, h.dbSession, h.sc, logger, tenant, user.ID, site.ID)
	if err == nil {
		err = ctx.Err()
	}
	if err != nil {
		return handleTenantIPBlockTxError(c, ctx, logger, err)
	}
	var block *cdbm.IPBlock
	var detail *cdbm.StatusDetail
	err = cdb.WithTx(ctx, h.dbSession, func(tx *cdb.Tx) error {
		lockedSite, err := getTenantIPBlockSite(ctx, logger, h.dbSession, tx, site.ID, tenant, true)
		if err != nil {
			return err
		}
		id := uuid.New()
		err = tx.TryAcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(id), nil)
		if err != nil {
			return err
		}
		if lockedSite.Config == nil || !lockedSite.Config.TenantSitePrefix {
			return cutil.NewAPIError(http.StatusPreconditionFailed, "Tenant-created IP Blocks are disabled for this Site", nil)
		}
		description := request.Description
		if description != nil && *description == "" {
			description = nil
		}
		block, err = cdbm.NewIPBlockDAO(h.dbSession).Create(ctx, tx, cdbm.IPBlockCreateInput{IPBlockID: &id, SitePrefixID: &id, Managed: cutil.GetPtr(false), TenantID: &tenant.ID,
			Name: request.Name, Description: description, Labels: request.Labels, SiteID: site.ID, InfrastructureProviderID: site.InfrastructureProviderID,
			Prefix: request.Prefix, PrefixLength: request.PrefixLength, ProtocolVersion: cdbm.IPBlockProtocolVersionV4,
			RoutingType: cdbm.IPBlockRoutingTypeDatacenterOnly, Status: cdbm.IPBlockStatusProvisioning, CreatedBy: &user.ID})
		if err != nil {
			return err
		}
		request.SitePrefixID, request.TenantOrg = id, tenant.Org
		apiErr := common.ExecuteCoreGRPCWithConflictPolicy(ctx, stc, corev1.Forge_CreateSitePrefix_FullMethodName, request.ToSitePrefixCreationRequest(), nil, uuid.NewString(), temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED, "")
		if apiErr != nil {
			return tenantIPBlockCoreError(logger, corev1.Forge_CreateSitePrefix_FullMethodName, apiErr)
		}
		detail, err = cdbm.NewStatusDetailDAO(h.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: block.ID.String(), Status: block.Status, Message: cutil.GetPtr(tenantIPBlockAcceptedMessage)})
		return err
	})
	if err != nil {
		return handleTenantIPBlockTxError(c, ctx, logger, err)
	}
	logger.Info().Msg("finishing API handler")
	c.Response().Header().Set(echo.HeaderLocation, strings.TrimRight(c.Request().URL.Path, "/")+"/"+block.ID.String())
	return c.JSON(http.StatusCreated, model.NewAPIIPBlock(block, []cdbm.StatusDetail{*detail}, nil))
}

// ~~~~~ GetAll Handler ~~~~~ //

// GetAllIPBlockHandler is the API Handler for getting all IPBlocks
type GetAllIPBlockHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewGetAllIPBlockHandler initializes and returns a new handler for getting all IPBlocks
func NewGetAllIPBlockHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) GetAllIPBlockHandler {
	return GetAllIPBlockHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Get all IPBlocks
// @Description Get all IPBlocks
// @Tags IPBlock
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param infrastructureProviderId query string false "Deprecated: Infrastructure Provider is now inferred from the org's membership"
// @Param tenantId query string false "Deprecated: Tenant is now inferred from the org's membership"
// @Param siteId query string true "ID of Site"
// @Param status query string false "Filter by status" e.g. 'Pending', 'Error'"
// @Param query query string false "Query input for full text search"
// @Param includeRelation query []string false "Related entities to include in response e.g. 'InfrastructureProvider', 'Tenant', 'Site'" collectionFormat(multi)
// @Param includeUsageStats query boolean false "IPBlock usage stats to include in response
// @Param pageNumber query integer false "Page number of results returned"
// @Param pageSize query integer false "Number of results per page"
// @Param orderBy query string false "Order by field"
// @Success 200 {object} []model.APIIPBlock
// @Router /v2/org/{org}/nico/ipblock [get]
func (gaipbh GetAllIPBlockHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("IPBlock", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// Validate pagination request
	pageRequest := pagination.PageRequest{}
	err := c.Bind(&pageRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding pagination request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request pagination data", nil)
	}

	// Validate request attributes
	err = pageRequest.Validate(cdbm.IPBlockOrderByFields)
	if err != nil {
		logger.Warn().Err(err).Msg("error validating pagination request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to validate pagination request data", err)
	}

	// Get and validate includeRelation params
	qParams := c.QueryParams()
	qIncludeRelations, errMsg := common.GetAndValidateQueryRelations(qParams, cdbm.IPBlockRelatedEntities)
	if errMsg != "" {
		logger.Warn().Msg(errMsg)
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, errMsg, nil)
	}

	// Check `includeUsageStats` in query
	includeUsageStats := false
	qius := c.QueryParam("includeUsageStats")
	if qius != "" {
		includeUsageStats, err = strconv.ParseBool(qius)
		if err != nil {
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid value specified for `includeUsageStats` query param", nil)
		}
	}

	provider, tenant, apiError := common.IsProviderOrTenant(ctx, logger, gaipbh.dbSession, org, dbUser, true, nil)
	if apiError != nil {
		return cutil.NewAPIErrorResponse(c, apiError.Code, apiError.Message, apiError.Data)
	}

	// Get and validate query params
	// Validate Site ID if provided
	var siteIDs []uuid.UUID

	if qSiteID := c.QueryParam("siteId"); qSiteID != "" {
		siteID, serr := uuid.Parse(qSiteID)
		if serr != nil {
			logger.Warn().Err(serr).Msg("error parsing siteId in query into uuid")
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Site ID in query", nil)
		}

		_, serr = cdbm.NewSiteDAO(gaipbh.dbSession).GetByID(ctx, nil, siteID, nil, false, false)
		if serr != nil {
			if serr == cdb.ErrDoesNotExist {
				return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site specified in query param does not exist", nil)
			}

			logger.Error().Err(serr).Msg("error retrieving Site from DB by ID")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Site specified in query param, DB error", nil)
		}

		siteIDs = append(siteIDs, siteID)
	}

	// Get query text for full text search from query param
	searchQuery := common.GetSearchQuery(c)
	if searchQuery != nil {
		cotel.SetAttribute(handlerSpan, attribute.String("query", *searchQuery))
	}

	// Get status from query param
	var statuses []string

	statusQuery := c.QueryParam("status")
	if statusQuery != "" {
		cotel.SetAttribute(handlerSpan, attribute.String("status", statusQuery))
		_, ok := cdbm.IPBlockStatusMap[statusQuery]
		if !ok {
			logger.Warn().Msgf("invalid value in status query: %v", statusQuery)
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Status value in query", nil)
		}
		statuses = append(statuses, statusQuery)
	}

	// Retrieve IP Blocks from DB
	ipbDAO := cdbm.NewIPBlockDAO(gaipbh.dbSession)

	ipbIDs := mapset.NewSet[uuid.UUID]()

	if provider != nil {
		// Retrieve all IP Blocks from Provider perspective
		providerFilter := cdbm.IPBlockFilterInput{
			SiteIDs:     siteIDs,
			Statuses:    statuses,
			SearchQuery: searchQuery,
		}
		providerFilter.SiteFabric(provider.ID)
		ipbs, _, err := ipbDAO.GetAll(ctx, nil, providerFilter, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)

		if err != nil {
			logger.Error().Err(err).Msg("error getting IPBlocks from db")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve IP Blocks, DB error", nil)
		}

		for _, ipb := range ipbs {
			ipbIDs.Add(ipb.ID)
		}
	}

	if tenant != nil {
		// Retrieve all IP Blocks from Tenant perspective
		tenantFilter := cdbm.IPBlockFilterInput{
			SiteIDs:     siteIDs,
			Statuses:    statuses,
			SearchQuery: searchQuery,
		}
		tenantFilter.TenantIDs = []uuid.UUID{tenant.ID}
		ipbs, _, err := ipbDAO.GetAll(ctx, nil, tenantFilter, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)

		if err != nil {
			logger.Error().Err(err).Msg("error getting IPBlocks from db")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve IP Blocks, DB error", nil)
		}

		for _, ipb := range ipbs {
			ipbIDs.Add(ipb.ID)
		}
	}

	// Retrieve the combined list of IP Blocks from Provider and Tenant perspectives
	ipbs, total, err := ipbDAO.GetAll(ctx, nil, cdbm.IPBlockFilterInput{
		IPBlockIDs: ipbIDs.ToSlice(),
	}, cdbp.PageInput{
		Offset:  pageRequest.Offset,
		Limit:   pageRequest.Limit,
		OrderBy: pageRequest.OrderBy,
	}, qIncludeRelations)

	if err != nil {
		logger.Error().Err(err).Msg("error getting IPBlocks from db")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve IP Blocks, DB error", nil)
	}

	// Get IPAM usage stats
	pagedIpbIDs := []string{}

	ipamStorage := ipam.NewIpamStorage(gaipbh.dbSession.DB, nil)
	puipbMap := map[uuid.UUID]*cipam.Usage{}

	// Loop through IP Blocks to populated paged IDs and IPAM usage stats
	for _, ipb := range ipbs {
		pagedIpbIDs = append(pagedIpbIDs, ipb.ID.String())

		if includeUsageStats && ipb.Managed {
			prefixUsage, serr := ipam.GetIpamUsageForIPBlock(ctx, ipamStorage, &ipb)
			if serr != nil {
				logger.Error().Err(serr).Msg("error retrieving ipam usage stats details for IPBlock")
			} else {
				puipbMap[ipb.ID] = prefixUsage
			}
		}
	}

	// Get status details
	sdDAO := cdbm.NewStatusDetailDAO(gaipbh.dbSession)

	ssds, serr := sdDAO.GetRecentByEntityIDs(ctx, nil, pagedIpbIDs, common.RECENT_STATUS_DETAIL_COUNT)
	if serr != nil {
		logger.Warn().Err(serr).Msg("error retrieving Status Details for IP Blocks from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to populate status history for IP Blocks", nil)
	}
	ssdMap := map[string][]cdbm.StatusDetail{}
	for _, ssd := range ssds {
		cssd := ssd
		ssdMap[ssd.EntityID] = append(ssdMap[ssd.EntityID], cssd)
	}

	// Create response
	apiIpbs := []*model.APIIPBlock{}

	// get status details
	for _, ipb := range ipbs {
		cipb := ipb
		cipu := puipbMap[ipb.ID]
		apiIpb := model.NewAPIIPBlock(&cipb, ssdMap[cipb.ID.String()], cipu)
		apiIpbs = append(apiIpbs, apiIpb)
	}

	// Create pagination response header
	pageReponse := pagination.NewPageResponse(*pageRequest.PageNumber, *pageRequest.PageSize, total, pageRequest.OrderByStr)
	pageHeader, err := json.Marshal(pageReponse)
	if err != nil {
		logger.Error().Err(err).Msg("error marshaling pagination response")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to generate pagination response header", nil)
	}

	c.Response().Header().Set(pagination.ResponseHeaderName, string(pageHeader))

	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusOK, apiIpbs)
}

// ~~~~~ GetAll Handler ~~~~~ //

// GetAllDerivedIPBlockHandler is the API Handler for getting details of derived IPBlocks from a parent IPBlock
type GetAllDerivedIPBlockHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewGetAllDerivedIPBlockHandler initializes and returns a new handler for getting derived IPBlocks
func NewGetAllDerivedIPBlockHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) GetAllDerivedIPBlockHandler {
	return GetAllDerivedIPBlockHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Get all Derived IPBlocks
// @Description Get all Derived IPBlocks for a given parent IPBlock
// @Tags IPBlock
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of IPBlock"
// @Param status query string false "Filter by status" e.g. 'Pending', 'Error'"
// @Param query query string false "Query input for full text search"
// @Param includeRelation query []string false "Related entities to include in response e.g. 'InfrastructureProvider', 'Tenant', 'Site'" collectionFormat(multi)
// @Success 200 {object} model.APIIPBlock
// @Router /v2/org/{org}/nico/ipblock/{id}/derived [get]
func (gadipbh GetAllDerivedIPBlockHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("IPBlock", "GetAllDerived", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// Validate org
	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("error validating org membership for User in request")
		} else {
			logger.Warn().Msg("could not validate org membership for user, access denied")
		}
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}

	// Validate role, Provider Admin/Viewer are allowed to retrieve all derived IP Blocks across Tenants
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.ProviderAdminRole, auth.ProviderViewerRole)
	if !ok {
		logger.Warn().Msg("user does not have Provider Admin role, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Provider Admin role with org", nil)
	}

	// Check that infrastructureProvider for org matches request
	ip, err := common.GetInfrastructureProviderForOrg(ctx, nil, gadipbh.dbSession, org)
	if err != nil {
		logger.Warn().Err(err).Msg("error getting infrastructure provider for org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to retrieve infrastructure provider", nil)
	}

	// Validate pagination request
	pageRequest := pagination.PageRequest{}
	err = c.Bind(&pageRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding pagination request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request pagination data", nil)
	}

	// Validate request attributes
	err = pageRequest.Validate(cdbm.IPBlockOrderByFields)
	if err != nil {
		logger.Warn().Err(err).Msg("error validating pagination request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to validate pagination request data", err)
	}

	// Get and validate includeRelation params
	qParams := c.QueryParams()
	qIncludeRelations, errMsg := common.GetAndValidateQueryRelations(qParams, cdbm.IPBlockRelatedEntities)
	if errMsg != "" {
		logger.Warn().Msg(errMsg)
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, errMsg, nil)
	}

	// Get ipBlock ID from URL param
	ipbStrID := c.Param("id")

	cotel.SetAttribute(handlerSpan, attribute.String("ipblock_id", ipbStrID))

	ipbID, err := uuid.Parse(ipbStrID)
	if err != nil {
		logger.Warn().Err(err).Msg("error parsing id in url into uuid")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid IP Block ID in URL", nil)
	}

	// Get query text for full text search from query param
	searchQuery := common.GetSearchQuery(c)
	if searchQuery != nil {
		cotel.SetAttribute(handlerSpan, attribute.String("query", *searchQuery))
	}

	// Get status from query param
	var statuses []string

	statusQuery := c.QueryParam("status")
	if statusQuery != "" {
		cotel.SetAttribute(handlerSpan, attribute.String("status", statusQuery))
		_, ok := cdbm.IPBlockStatusMap[statusQuery]
		if !ok {
			logger.Warn().Msgf("invalid value in status query: %v", statusQuery)
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Status value in query", nil)
		}
		statuses = append(statuses, statusQuery)
	}

	ipbDAO := cdbm.NewIPBlockDAO(gadipbh.dbSession)

	// The requested parent must be a root belonging to this provider.
	parentFilter := cdbm.IPBlockFilterInput{}
	parentFilter.SiteFabric(ip.ID)
	ipb, err := ipbDAO.GetOne(ctx, nil, ipbID, parentFilter, nil)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not find parent IPBlock with specified ID", nil)
		}
		logger.Error().Err(err).Msg("error retrieving parent IPBlock DB entity")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve parent IP Blocks, error communicating with DB", nil)
	}

	// Get allocation constraints by resourcetype ID (parent IPBlock)
	acDAO := cdbm.NewAllocationConstraintDAO(gadipbh.dbSession)
	acs, _, err := acDAO.GetAll(ctx, nil, cdbm.AllocationConstraintFilterInput{
		ResourceType:    cutil.GetPtr(cdbm.AllocationResourceTypeIPBlock),
		ResourceTypeIDs: []uuid.UUID{ipb.ID},
	}, cdbp.PageInput{Limit: cutil.GetPtr(cdbp.TotalLimit)}, nil)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Allocation Constraints for parent IPBlock from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Allocation Constraints for parent IPBlock", nil)
	}

	childIPBlockIDs := []uuid.UUID{}
	for _, ac := range acs {
		if ac.DerivedResourceID != nil {
			childIPBlockIDs = append(childIPBlockIDs, *ac.DerivedResourceID)
		}
	}

	// Create response
	apiIpbs := []*model.APIIPBlock{}

	// Get all derived IPBlocks from IDs
	dipbs, total, err := ipbDAO.GetAll(
		ctx,
		nil,
		cdbm.IPBlockFilterInput{
			Statuses:    statuses,
			SearchQuery: searchQuery,
			IPBlockIDs:  childIPBlockIDs,
		},
		cdbp.PageInput{
			Offset:  pageRequest.Offset,
			Limit:   pageRequest.Limit,
			OrderBy: pageRequest.OrderBy,
		},
		qIncludeRelations,
	)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving derived IPBlocks from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve derived IPBlocks", nil)
	}

	// Get status details for derived IPBlocks
	sdEntityIDs := []string{}
	for _, dipb := range dipbs {
		sdEntityIDs = append(sdEntityIDs, dipb.ID.String())
	}

	sdDAO := cdbm.NewStatusDetailDAO(gadipbh.dbSession)
	dssds, err := sdDAO.GetRecentByEntityIDs(ctx, nil, sdEntityIDs, common.RECENT_STATUS_DETAIL_COUNT)
	if err != nil {
		logger.Warn().Err(err).Msg("error retrieving Status Details for derived IP Blocks from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to populate status history for derived IP Blocks", nil)
	}

	dssdMap := map[string][]cdbm.StatusDetail{}
	for _, dssd := range dssds {
		cssd := dssd
		dssdMap[dssd.EntityID] = append(dssdMap[dssd.EntityID], cssd)
	}

	// Prepare derived blocks details
	for _, ipb := range dipbs {
		cipb := ipb
		apiIpb := model.NewAPIIPBlock(&cipb, dssdMap[cipb.ID.String()], nil)
		apiIpbs = append(apiIpbs, apiIpb)
	}

	// Create pagination response header
	pageReponse := pagination.NewPageResponse(*pageRequest.PageNumber, *pageRequest.PageSize, total, pageRequest.OrderByStr)
	pageHeader, err := json.Marshal(pageReponse)
	if err != nil {
		logger.Error().Err(err).Msg("error marshaling pagination response")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to generate pagination response header", nil)
	}

	c.Response().Header().Set(pagination.ResponseHeaderName, string(pageHeader))

	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusOK, apiIpbs)
}

// ~~~~~ Get Handler ~~~~~ //

// GetIPBlockHandler is the API Handler for retrieving IPBlock
type GetIPBlockHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewGetIPBlockHandler initializes and returns a new handler to retrieve IPBlock
func NewGetIPBlockHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) GetIPBlockHandler {
	return GetIPBlockHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Retrieve the IPBlock
// @Description Retrieve the IPBlock
// @Tags IPBlock
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of IPBlock"
// @Param infrastructureProviderId query string false "Deprecated: Infrastructure Provider is now inferred from the org's membership"
// @Param tenantId query string false "Deprecated: Tenant is now inferred from the org's membership"
// @Param includeRelation query []string false "Related entities to include in response e.g. 'InfrastructureProvider', 'Tenant', 'Site'" collectionFormat(multi)
// @Param includeUsageStats query boolean false "IPBlock usage stats to include in response
// @Success 200 {object} model.APIIPBlock
// @Router /v2/org/{org}/nico/ipblock/{id} [get]
func (gipbh GetIPBlockHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("IPBlock", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	// Get and validate includeRelation params
	qParams := c.QueryParams()
	qIncludeRelations, errMsg := common.GetAndValidateQueryRelations(qParams, cdbm.IPBlockRelatedEntities)
	if errMsg != "" {
		logger.Warn().Msg(errMsg)
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, errMsg, nil)
	}

	// Get ipBlock ID from URL param
	ipbStrID := c.Param("id")

	cotel.SetAttribute(handlerSpan, attribute.String("ipblock_id", ipbStrID))

	ipbID, err := uuid.Parse(ipbStrID)
	if err != nil {
		logger.Warn().Err(err).Msg("error parsing id in url into uuid")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid IP Block ID in URL", nil)
	}

	// Check `includeUsageStats` in query
	includeUsageStats := false
	qius := c.QueryParam("includeUsageStats")
	if qius != "" {
		includeUsageStats, err = strconv.ParseBool(qius)
		if err != nil {
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid value specified for `includeUsageStats` query param", nil)
		}
	}

	provider, tenant, apiError := common.IsProviderOrTenant(ctx, logger, gipbh.dbSession, org, dbUser, true, nil)
	if apiError != nil {
		return cutil.NewAPIErrorResponse(c, apiError.Code, apiError.Message, apiError.Data)
	}

	ipbDAO := cdbm.NewIPBlockDAO(gipbh.dbSession)

	var ipb *cdbm.IPBlock
	if provider != nil {
		providerFilter := cdbm.IPBlockFilterInput{}
		providerFilter.ProviderVisible(provider.ID)
		ipb, err = ipbDAO.GetOne(ctx, nil, ipbID, providerFilter, qIncludeRelations)
		if err != nil && !errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Error().Err(err).Msg("error retrieving IPBlock visible to provider from DB")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve IP Block, DB error", nil)
		}
	}

	if ipb == nil && tenant != nil {
		tenantFilter := cdbm.IPBlockFilterInput{}
		tenantFilter.TenantIDs = []uuid.UUID{tenant.ID}
		ipb, err = ipbDAO.GetOne(ctx, nil, ipbID, tenantFilter, qIncludeRelations)
		if err != nil && !errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Error().Err(err).Msg("error retrieving IPBlock visible to tenant from DB")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve IP Block, DB error", nil)
		}
	}

	if ipb == nil {
		logger.Warn().Str("IP Block ID", ipbID.String()).Msg("IPBlock not visible to org")
		return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not find IP Block with specified ID", nil)
	}

	// Get status details
	sdDAO := cdbm.NewStatusDetailDAO(gipbh.dbSession)

	ssds, err := sdDAO.GetRecentByEntityIDs(ctx, nil, []string{ipb.ID.String()}, common.RECENT_STATUS_DETAIL_COUNT)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Status Details for IPBlock from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Status Details for IPBlock", nil)
	}

	// Get IPAM usage stats
	var puipb *cipam.Usage
	if includeUsageStats && ipb.Managed {
		// Get Usage stats from IPAM for the IPBlock
		ipamStorage := ipam.NewIpamStorage(gipbh.dbSession.DB, nil)
		puipb, err = ipam.GetIpamUsageForIPBlock(ctx, ipamStorage, ipb)
		if err != nil {
			logger.Error().Err(err).Msg("error retrieving ipam usage stats details for IPBlock")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Usage Stats Details for IPBlock", nil)
		}
	}

	// Create API response
	apiIPBlock := model.NewAPIIPBlock(ipb, ssds, puipb)

	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusOK, apiIPBlock)
}

// ~~~~~ Update Handler ~~~~~ //

// UpdateIPBlockHandler is the API Handler for updating a IPBlock
type UpdateIPBlockHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	sc        *sc.ClientPool
	cfg       *config.Config
}

// NewUpdateIPBlockHandler initializes and returns a new handler for updating IPBlock
func NewUpdateIPBlockHandler(dbSession *cdb.Session, tc temporalClient.Client, scp *sc.ClientPool, cfg *config.Config) UpdateIPBlockHandler {
	return UpdateIPBlockHandler{
		dbSession: dbSession,
		tc:        tc,
		sc:        scp,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Update an existing IPBlock
// @Description Update an existing IPBlock
// @Tags IPBlock
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of IPBlock"
// @Param message body model.APIIPBlockUpdateRequest true "IPBlock update request"
// @Success 200 {object} model.APIIPBlock
// @Router /v2/org/{org}/nico/ipblock/{id} [patch]
func (uipbh UpdateIPBlockHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("IPBlock", "Update", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	ip, tenant, apiErr := common.IsProviderOrTenant(ctx, logger, uipbh.dbSession, org, dbUser, false, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	// Get ipBlock ID from URL param
	ipbStrID := c.Param("id")

	cotel.SetAttribute(handlerSpan, attribute.String("ipblock_id", ipbStrID))

	ipbID, err := uuid.Parse(ipbStrID)
	if err != nil {
		logger.Warn().Err(err).Msg("error parsing id in url into uuid")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid IPBlock ID in URL", nil)
	}

	ipbDAO := cdbm.NewIPBlockDAO(uipbh.dbSession)

	if tenant != nil {
		tenantCtx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
		defer cancel()
		block, err := ipbDAO.GetOne(tenantCtx, nil, ipbID, cdbm.IPBlockFilterInput{TenantIDs: []uuid.UUID{tenant.ID}, Managed: cutil.GetPtr(false), CoreLinkedOnly: true}, nil)
		if err == nil {
			return uipbh.handleTenantRequest(c, tenantCtx, logger, tenant, block)
		}
		if !errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Error().Err(err).Msg("failed to determine IP Block management")
			return handleTenantIPBlockTxError(c, tenantCtx, logger, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve IP Block", nil).WithCause(err))
		}
		if ip == nil {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "IP Block not found", nil)
		}
	}

	// Validate request
	// Bind request data to API model
	apiRequest := model.APIIPBlockUpdateRequest{}
	err = c.Bind(&apiRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}

	// Validate request attributes
	verr := apiRequest.Validate()
	if verr != nil {
		logger.Warn().Err(verr).Msg("error validating IP Block update request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating IP Block update request data", verr)
	}

	providerFilter := cdbm.IPBlockFilterInput{}
	providerFilter.ProviderVisible(ip.ID)
	ipb, err := ipbDAO.GetOne(ctx, nil, ipbID, providerFilter, nil)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Warn().Str("IP Block ID", ipbID.String()).Msg("IPBlock not visible to provider")
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not retrieve IPBlock to update", nil)
		}
		logger.Error().Err(err).Msg("error retrieving provider IPBlock DB entity")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve IPBlock, DB error", nil)
	}

	var names []string
	if apiRequest.Name != nil {
		names = append(names, *apiRequest.Name)
	}

	// Check if an ipblock already exists for the provider with given name at the site
	if apiRequest.Name != nil && *apiRequest.Name != ipb.Name {
		ipbs, tot, serr := ipbDAO.GetAll(
			ctx,
			nil,
			cdbm.IPBlockFilterInput{
				SiteIDs:                   []uuid.UUID{ipb.SiteID},
				InfrastructureProviderIDs: []uuid.UUID{ip.ID},
				Names:                     names,
				ExcludeDerived:            true,
			},
			cdbp.PageInput{},
			nil,
		)
		if serr != nil {
			logger.Error().Err(serr).Msg("db error checking for name uniqueness of ip block")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to update IPBlock due to db error", nil)
		}
		if tot > 0 {
			return cutil.NewAPIErrorResponse(c, http.StatusConflict, "Another IP Block with same name already exists for this Site and Provider", validation.Errors{
				"id": errors.New(ipbs[0].ID.String()),
			})
		}
	}

	// Update IPBlock in DB
	var ssds []cdbm.StatusDetail
	ipb, err = cdb.WithTxResult(ctx, uipbh.dbSession, func(tx *cdb.Tx) (*cdbm.IPBlock, error) {
		updated, derr := ipbDAO.Update(
			ctx,
			tx,
			cdbm.IPBlockUpdateInput{
				IPBlockID:   ipbID,
				Name:        apiRequest.Name,
				Description: apiRequest.Description,
				Labels:      apiRequest.Labels,
			},
		)
		if derr != nil {
			logger.Error().Err(derr).Msg("error updating IPBlock in DB")
			return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to update IPBlock", nil)
		}

		sdDAO := cdbm.NewStatusDetailDAO(uipbh.dbSession)
		var sderr error
		ssds, _, sderr = sdDAO.GetAll(ctx, tx, cdbm.StatusDetailFilterInput{EntityIDs: []string{updated.ID.String()}}, cdbp.PageInput{Limit: cutil.GetPtr(pagination.MaxPageSize)})
		if sderr != nil {
			logger.Error().Err(sderr).Msg("error retrieving Status Details for IPBlock from DB")
			return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Status Details for IPBlock", nil)
		}
		return updated, nil
	})
	if err != nil {
		return common.HandleTxError(c, logger, err, "Failed to update IPBlock due to DB transaction error")
	}

	// Create response
	apiInstance := model.NewAPIIPBlock(ipb, ssds, nil)

	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusOK, apiInstance)
}

func (h UpdateIPBlockHandler) handleTenantRequest(c echo.Context, ctx context.Context, logger zerolog.Logger, tenant *cdbm.Tenant, block *cdbm.IPBlock) error {
	var request model.APITenantIPBlockUpdateRequest
	err := c.Bind(&request)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	err = request.ValidateTenant()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating IP Block update request data", err)
	}
	site, err := getTenantIPBlockSite(ctx, logger, h.dbSession, nil, block.SiteID, tenant, true)
	if err != nil {
		return handleTenantIPBlockTxError(c, ctx, logger, err)
	}
	stc, apiErr := common.GetRegisteredSiteClient(logger, h.sc, site)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	var details []cdbm.StatusDetail
	err = cdb.WithTx(ctx, h.dbSession, func(tx *cdb.Tx) error {
		_, err := getTenantIPBlockSite(ctx, logger, h.dbSession, tx, site.ID, tenant, true)
		if err != nil {
			return err
		}
		block, err = lockTenantIPBlock(ctx, h.dbSession, tx, block, tenant.ID)
		if err != nil {
			return err
		}
		if block.Status == cdbm.IPBlockStatusDeleting {
			return cutil.NewAPIError(http.StatusConflict, "IP Block is being deleted", nil)
		}
		// Preserve Core labels and fence a metadata update against concurrent writers.
		prefixes := &corev1.SitePrefixList{}
		apiErr := common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_FindSitePrefixesByIds_FullMethodName, block.ToSitePrefixesByIdsRequest(), prefixes, "")
		if apiErr != nil {
			return tenantIPBlockCoreError(logger, corev1.Forge_FindSitePrefixesByIds_FullMethodName, apiErr)
		}
		if len(prefixes.SitePrefixes) != 1 {
			return cutil.NewAPIError(http.StatusNotFound, "Core SitePrefix not found", nil)
		}
		current := prefixes.SitePrefixes[0]
		if current.GetId().GetValue() != block.SitePrefixID.String() || current.GetConfig().GetTenantOrganizationId() != tenant.Org || current.GetMetadata() == nil || current.Version == "" || current.GetConfig().GetPrefix() != fmt.Sprintf("%s/%d", block.Prefix, block.PrefixLength) {
			return cutil.NewAPIError(http.StatusBadGateway, "Core returned an inconsistent SitePrefix", nil)
		}
		request.SitePrefixID, request.TenantOrg = *block.SitePrefixID, tenant.Org
		coreRequest := request.ToSitePrefixUpdateRequest(current)
		apiErr = common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_UpdateSitePrefix_FullMethodName, coreRequest, nil, "")
		if apiErr != nil {
			return tenantIPBlockCoreError(logger, corev1.Forge_UpdateSitePrefix_FullMethodName, apiErr)
		}
		description := &coreRequest.Metadata.Description
		clearDescription := coreRequest.Metadata.Description == ""
		if clearDescription {
			// Normalize an empty Core description, including recovery after an uncertain update.
			description = nil
		}
		// Like the inventory sync, store the labels Core now holds. The DAO does not write
		// nil labels, so an empty map clears them.
		var labels cdbm.Labels
		labels.FromProto(coreRequest.Metadata.Labels)
		if labels == nil {
			labels = cdbm.Labels{}
		}
		block, err = cdbm.NewIPBlockDAO(h.dbSession).Update(ctx, tx, cdbm.IPBlockUpdateInput{IPBlockID: block.ID, Name: &coreRequest.Metadata.Name, Description: description, Labels: labels})
		if err != nil {
			return err
		}
		if clearDescription {
			block, err = cdbm.NewIPBlockDAO(h.dbSession).Clear(ctx, tx, cdbm.IPBlockClearInput{IPBlockID: block.ID, Description: true})
			if err != nil {
				return err
			}
		}
		details, err = cdbm.NewStatusDetailDAO(h.dbSession).GetRecentByEntityIDs(ctx, tx, []string{block.ID.String()}, common.RECENT_STATUS_DETAIL_COUNT)
		return err
	})
	if err != nil {
		return handleTenantIPBlockTxError(c, ctx, logger, err)
	}
	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusOK, model.NewAPIIPBlock(block, details, nil))
}

// ~~~~~ Delete Handler ~~~~~ //

// DeleteIPBlockHandler is the API Handler for deleting a IPBlock
type DeleteIPBlockHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	sc        *sc.ClientPool
	cfg       *config.Config
}

// NewDeleteIPBlockHandler initializes and returns a new handler for deleting IPBlock
func NewDeleteIPBlockHandler(dbSession *cdb.Session, tc temporalClient.Client, scp *sc.ClientPool, cfg *config.Config) DeleteIPBlockHandler {
	return DeleteIPBlockHandler{
		dbSession: dbSession,
		tc:        tc,
		sc:        scp,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Delete an existing IPBlock
// @Description Delete an existing IPBlock
// @Tags IPBlock
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of IPBlock"
// @Success 202
// @Router /v2/org/{org}/nico/ipblock/{id} [delete]
func (dipbh DeleteIPBlockHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("IPBlock", "Delete", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}
	if dbUser == nil {
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	ip, tenant, apiErr := common.IsProviderOrTenant(ctx, logger, dipbh.dbSession, org, dbUser, false, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	// Get ipBlock ID from URL param
	ipbStrID := c.Param("id")

	cotel.SetAttribute(handlerSpan, attribute.String("ipblock_id", ipbStrID))

	ipbID, err := uuid.Parse(ipbStrID)
	if err != nil {
		logger.Warn().Err(err).Msg("error parsing id in url into uuid")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid IP Block ID in URL", nil)
	}

	logger.Info().Str("IP Block ID", ipbStrID).Msg("deleting IP Block")

	ipbDAO := cdbm.NewIPBlockDAO(dipbh.dbSession)

	if tenant != nil {
		tenantCtx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
		defer cancel()
		block, err := ipbDAO.GetOne(tenantCtx, nil, ipbID, cdbm.IPBlockFilterInput{TenantIDs: []uuid.UUID{tenant.ID}, Managed: cutil.GetPtr(false), CoreLinkedOnly: true}, nil)
		if err == nil {
			return dipbh.handleTenantRequest(c, tenantCtx, logger, tenant, block)
		}
		if !errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Error().Err(err).Msg("failed to determine IP Block management")
			return handleTenantIPBlockTxError(c, tenantCtx, logger, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve IP Block", nil).WithCause(err))
		}
		if ip == nil {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "IP Block not found", nil)
		}
	}

	siteFabricFilter := cdbm.IPBlockFilterInput{}
	siteFabricFilter.SiteFabric(ip.ID)
	ipb, err := ipbDAO.GetOne(ctx, nil, ipbID, siteFabricFilter, nil)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			logger.Warn().Str("IP Block ID", ipbID.String()).Msg("IPBlock not visible to provider")
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Specified IP Block does not exist, or has been deleted", nil)
		}
		logger.Error().Str("IP Block ID", ipbID.String()).Err(err).Msg("error retrieving provider IP Block DB entity")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve IPBlock, DB error", nil)
	}
	const coreLinkedDeleteMessage = "This IP Block is managed by the Site configuration. Remove its configured address range instead"
	if ipb.SitePrefixID != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusConflict, coreLinkedDeleteMessage, nil)
	}

	err = cdb.WithTx(ctx, dipbh.dbSession, func(tx *cdb.Tx) error {
		lockedIPBlock, derr := ipbDAO.GetByIDForUpdate(ctx, tx, ipbID)
		if derr != nil {
			if errors.Is(derr, cdb.ErrDoesNotExist) {
				return cutil.NewAPIError(http.StatusNotFound, "Specified IP Block does not exist, or has been deleted", nil)
			}
			logger.Error().Err(derr).Msg("error locking IP Block in DB")
			return cutil.NewAPIError(http.StatusInternalServerError, "Error locking IP Block, DB error", nil)
		}
		if lockedIPBlock.SitePrefixID != nil {
			return cutil.NewAPIError(http.StatusConflict, coreLinkedDeleteMessage, nil)
		}

		// Check for allocations while holding the root's lock. A child that
		// commits first is visible here; a later child must wait for deletion.
		acDAO := cdbm.NewAllocationConstraintDAO(dipbh.dbSession)
		_, acCount, derr := acDAO.GetAll(ctx, tx, cdbm.AllocationConstraintFilterInput{
			ResourceType:    cutil.GetPtr(cdbm.AllocationResourceTypeIPBlock),
			ResourceTypeIDs: []uuid.UUID{lockedIPBlock.ID},
		}, cdbp.PageInput{}, nil)
		if derr != nil {
			logger.Error().Err(derr).Msg("error getting allocation constraints")
			return cutil.NewAPIError(http.StatusInternalServerError, "Error retrieving Allocations for IP Block", nil)
		}
		if acCount > 0 {
			logger.Warn().Msg("allocation constraints exist for ipBlock")
			return cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("%v Allocations exist for IP Block, unable to delete", acCount), nil)
		}

		// Delete IPBlock in DB
		derr = ipbDAO.Delete(ctx, tx, ipbID)
		if derr != nil {
			logger.Error().Err(derr).Msg("error deleting IP Block in DB")
			return cutil.NewAPIError(http.StatusInternalServerError, "Error deleting IP Block, DB error", nil)
		}

		// delete IPAM entry for this ipBlock
		ipamStorage := ipam.NewIpamStorage(dipbh.dbSession.DB, tx.GetBunTx())
		derr = ipam.DeleteIpamEntryForIPBlock(ctx, ipamStorage, lockedIPBlock.Prefix, lockedIPBlock.PrefixLength, lockedIPBlock.RoutingType, lockedIPBlock.InfrastructureProviderID.String(), lockedIPBlock.SiteID.String())
		if derr != nil {
			logger.Error().Err(derr).Msg("failed to delete IPAM record for IP Block")
			return cutil.NewAPIError(http.StatusInternalServerError, fmt.Sprintf("Could not delete IPAM entry for IP Block. Details: %s", derr.Error()), nil)
		}
		return nil
	})
	if err != nil {
		return common.HandleTxError(c, logger, err, "Failed to delete IPBlock due to DB transaction error")
	}

	// Create response
	logger.Info().Msg("finishing API handler")

	return c.JSON(http.StatusAccepted, model.NewAPIDeletionAcceptedResponse())
}

func (h DeleteIPBlockHandler) handleTenantRequest(c echo.Context, ctx context.Context, logger zerolog.Logger, tenant *cdbm.Tenant, block *cdbm.IPBlock) error {
	// Ownership still authorizes retirement after the last Allocation removes TenantSite.
	site, err := getTenantIPBlockSite(ctx, logger, h.dbSession, nil, block.SiteID, tenant, false)
	if err != nil {
		return handleTenantIPBlockTxError(c, ctx, logger, err)
	}
	stc, apiErr := common.GetRegisteredSiteClient(logger, h.sc, site)
	if apiErr != nil {
		return cutil.NewAPIErrorResponse(c, apiErr.Code, apiErr.Message, nil)
	}
	err = cdb.WithTx(ctx, h.dbSession, func(tx *cdb.Tx) error {
		_, err := getTenantIPBlockSite(ctx, logger, h.dbSession, tx, site.ID, tenant, false)
		if err != nil {
			return err
		}
		block, err = lockTenantIPBlock(ctx, h.dbSession, tx, block, tenant.ID)
		if err != nil {
			return err
		}
		alreadyDeleting := block.Status == cdbm.IPBlockStatusDeleting
		if !alreadyDeleting {
			block, err = cdbm.NewIPBlockDAO(h.dbSession).Update(ctx, tx, cdbm.IPBlockUpdateInput{IPBlockID: block.ID, Status: cutil.GetPtr(cdbm.IPBlockStatusDeleting)})
			if err != nil {
				return err
			}
		}
		// Re-send retirement for a restored block or a previous unknown result.
		apiErr := common.ExecuteCoreGRPCWithConflictPolicy(ctx, stc, corev1.Forge_DeleteSitePrefix_FullMethodName, block.ToDeletionRequestProto(tenant.Org), nil, uuid.NewString(), temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_UNSPECIFIED, "")
		statusMessage := tenantIPBlockAcceptedMessage
		if apiErr != nil && apiErr.Code == http.StatusNotFound {
			statusMessage = "Core reported SitePrefix absent; waiting for inventory"
			apiErr = nil
		}
		if apiErr != nil {
			return tenantIPBlockCoreError(logger, corev1.Forge_DeleteSitePrefix_FullMethodName, apiErr)
		}
		if !alreadyDeleting {
			_, err = cdbm.NewStatusDetailDAO(h.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: block.ID.String(), Status: block.Status, Message: &statusMessage})
		}
		return err
	})
	if err != nil {
		return handleTenantIPBlockTxError(c, ctx, logger, err)
	}
	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusAccepted, model.NewAPIDeletionAcceptedResponse())
}

// Recheck effective access and registration under the lifecycle lock at admission.
func getTenantIPBlockSite(ctx context.Context, logger zerolog.Logger, session *cdb.Session, tx *cdb.Tx, siteID uuid.UUID, tenant *cdbm.Tenant, requireAccess bool) (*cdbm.Site, error) {
	if tx != nil {
		err := tx.TryAcquireSharedAdvisoryLock(ctx, siteTenantIPBlockLockID(siteID), nil)
		if err != nil {
			return nil, err
		}
	}
	site, err := cdbm.NewSiteDAO(session).GetByID(ctx, tx, siteID, nil, false, false)
	if errors.Is(err, cdb.ErrDoesNotExist) {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Site does not exist", nil)
	}
	if err != nil {
		return nil, err
	}
	if requireAccess {
		err = common.ValidateTenantSiteAccess(ctx, tx, session, tenant, siteID)
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, cutil.NewAPIError(http.StatusForbidden, "Tenant does not have access to this Site", nil)
		}
		if err != nil {
			logger.Error().Err(err).Msg("failed to validate Site access")
			return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to validate Site access", nil).WithCause(err)
		}
	}
	if site.Status != cdbm.SiteStatusRegistered {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Site is not Registered", nil)
	}
	return site, nil
}

func lockTenantIPBlock(ctx context.Context, session *cdb.Session, tx *cdb.Tx, block *cdbm.IPBlock, tenantID uuid.UUID) (*cdbm.IPBlock, error) {
	err := tx.TryAcquireAdvisoryLock(ctx, cdbm.SitePrefixIPBlockLockID(*block.SitePrefixID), nil)
	if err != nil {
		return nil, err
	}
	block, err = cdbm.NewIPBlockDAO(session).GetByIDForUpdate(ctx, tx, block.ID)
	if errors.Is(err, cdb.ErrDoesNotExist) {
		return nil, cutil.NewAPIError(http.StatusNotFound, "IP Block not found", nil)
	}
	if err != nil {
		return nil, err
	}
	if block.Managed || block.TenantID == nil || *block.TenantID != tenantID || block.SitePrefixID == nil {
		return nil, cutil.NewAPIError(http.StatusNotFound, "IP Block not found", nil)
	}
	return block, nil
}

func tenantIPBlockCoreError(logger zerolog.Logger, method string, apiErr *cutil.APIError) *cutil.APIError {
	// Core errors can contain provider configuration or other tenants' aggregate usage.
	logAPIError(logger, apiErr, "tenant IP Block Core request failed")
	if method == corev1.Forge_CreateSitePrefix_FullMethodName && apiErr.Code == http.StatusNotFound {
		return cutil.NewAPIError(http.StatusServiceUnavailable, "Tenant setup at this Site is incomplete. Retry creation after setup completes.", nil)
	}
	if apiErr.Code == http.StatusGatewayTimeout {
		return cutil.NewAPIError(apiErr.Code, "Tenant IP Block request timed out", nil)
	}
	message := "Core IP Block request failed: " + http.StatusText(apiErr.Code)
	var coreErr *tp.ApplicationError
	if errors.As(apiErr, &coreErr) {
		switch coreErr.Type() {
		case swe.ErrTypeNICoInvalidArgument, swe.ErrTypeCarbideInvalidArgument:
			if method == corev1.Forge_CreateSitePrefix_FullMethodName {
				message = "Check that the prefix is permitted at this Site and does not overlap an existing prefix"
			}
		case swe.ErrTypeNICoResourceExhausted:
			message = "IP Block capacity reached. Release unused IP Blocks or contact the Site provider"
		case swe.ErrTypeNICoFailedPrecondition, swe.ErrTypeCarbideFailedPrecondition:
			message = "IP Block precondition failed. Refresh the resource and verify its state before retrying"
		}
	}
	return cutil.NewAPIError(apiErr.Code, message, nil)
}

func handleTenantIPBlockTxError(c echo.Context, ctx context.Context, logger zerolog.Logger, err error) error {
	if errors.Is(err, context.DeadlineExceeded) || (errors.Is(err, sql.ErrTxDone) && errors.Is(ctx.Err(), context.DeadlineExceeded)) {
		return cutil.NewAPIErrorResponse(c, http.StatusGatewayTimeout, "Tenant IP Block request timed out", nil)
	}
	if errors.Is(err, cdb.ErrXactAdvisoryLockFailed) {
		return cutil.NewAPIErrorResponse(c, http.StatusConflict, tenantIPBlockLockConflictMessage, nil)
	}
	return common.HandleTxError(c, logger, err, "Failed to mutate tenant IP Block")
}
