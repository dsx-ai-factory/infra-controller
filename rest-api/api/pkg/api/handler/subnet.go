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
	"slices"
	"strconv"
	"time"

	"github.com/labstack/echo/v4"

	cip "github.com/NVIDIA/infra-controller/rest-api/ipam"

	"go.opentelemetry.io/otel/attribute"
	temporalEnums "go.temporal.io/api/enums/v1"
	"go.temporal.io/api/serviceerror"
	temporalClient "go.temporal.io/sdk/client"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/grpc/codes"

	validation "github.com/go-ozzo/ozzo-validation/v4"
	"github.com/google/uuid"
	"github.com/jackc/pgerrcode"
	"github.com/jackc/pgx/v5/pgconn"

	"github.com/NVIDIA/infra-controller/rest-api/api/internal/config"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/ipam"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"

	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	"github.com/NVIDIA/infra-controller/rest-api/workflow/pkg/queue"
)

const DefaultReservedIPCount = 2

// ~~~~~ Create Handler ~~~~~ //

// CreateSubnetHandler creates IPv4 Subnets for Ethernet virtualizer VPCs.
// FNN VPCs use the separate VPC Prefix resource.
type CreateSubnetHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewCreateSubnetHandler initializes and returns a new handler for creating Subnet
func NewCreateSubnetHandler(dbSession *cdb.Session, tc temporalClient.Client, scp *sc.ClientPool, cfg *config.Config) CreateSubnetHandler {
	return CreateSubnetHandler{
		dbSession: dbSession,
		tc:        tc,
		scp:       scp,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Create Subnet
// @Description Creates an IPv4 Subnet in an Ethernet virtualizer VPC. FNN VPCs use VPC Prefixes.
// @Tags Subnet
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param message body model.APISubnetCreateRequest true "Subnet creation request"
// @Success 201 {object} model.APISubnet
// @Router /v2/org/{org}/nico/subnet [post]
func (csh CreateSubnetHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Subnet", "Create", c)
	ctx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
	defer cancel()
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

	// Validate role, only Tenant Admins are allowed to interact with Subnet endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	// Validate request
	// Bind request data to API model
	apiRequest := model.APISubnetCreateRequest{}
	err = c.Bind(&apiRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	// Validate request attributes
	verr := apiRequest.Validate()
	if verr != nil {
		logger.Warn().Err(verr).Msg("error validating Subnet creation request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Subnet creation request data", verr)
	}

	// Validate the tenant for which this Subnet is being created
	tenant, err := common.GetTenantForOrg(ctx, nil, csh.dbSession, org)
	if err != nil {
		logger.Warn().Err(err).Msg("error getting tenant from org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error retrieving Tenant from org", nil)
	}
	vpcID, err := uuid.Parse(apiRequest.VpcID)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid VPC ID", nil)
	}
	blockID, err := uuid.Parse(*apiRequest.IPv4BlockID)
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid IPv4 Block ID", nil)
	}

	subnetID := uuid.New()
	sDAO := cdbm.NewSubnetDAO(csh.dbSession)
	var subnet *cdbm.Subnet
	var ssd *cdbm.StatusDetail
	var vpc *cdbm.Vpc
	var stc temporalClient.Client
	err = cdb.WithTxOpts(ctx, csh.dbSession, &sql.TxOptions{Isolation: sql.LevelReadCommitted}, func(tx *cdb.Tx) error {
		// VPC deletion checks for subnets after taking its write lock. Holding
		// a shared lock here lets it see this child before removing its parent.
		parent, err := cdbm.NewVpcDAO(csh.dbSession).TryGetForSubnetCreation(ctx, tx, tenant.ID, vpcID)
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return cutil.NewAPIError(http.StatusBadRequest, "Could not find VPC specified in request", nil)
		}
		if err != nil {
			var pgErr *pgconn.PgError
			if errors.As(err, &pgErr) && pgErr.Code == pgerrcode.LockNotAvailable {
				return cutil.NewAPIError(http.StatusConflict, "VPC is being modified. Retry creating the Subnet", nil).WithRetryable(true)
			}
			logger.Error().Err(err).Str("vpcID", vpcID.String()).Msg("failed to lock parent VPC for Subnet creation")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve parent VPC for Subnet creation", nil)
		}
		vpc = parent

		// A nil `NetworkVirtualizationType` represents legacy Ethernet virtualizer VPCs.
		if vpc.NetworkVirtualizationType != nil && *vpc.NetworkVirtualizationType != cdbm.VpcEthernetVirtualizer {
			return cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("VPC: %v must be an Ethernet virtualizer VPC for REST Subnet creation", vpc.ID), nil)
		}

		// Verify if vpc is ready
		if vpc.ControllerVpcID == nil || vpc.Status != cdbm.VpcStatusReady {
			logger.Warn().Msgf("VPC: %v specified in request data must be in Ready state in order to create Subnet", apiRequest.VpcID)
			return cutil.NewAPIError(http.StatusBadRequest, "VPC specified in request data must be in Ready state in order to create Subnet", nil)
		}

		// Verify if site is ready
		stDAO := cdbm.NewSiteDAO(csh.dbSession)
		site, err := stDAO.GetByID(ctx, tx, vpc.SiteID, nil, false, false)
		if err != nil {
			if errors.Is(err, cdb.ErrDoesNotExist) {
				return cutil.NewAPIError(http.StatusBadRequest, "Could not find Site associated with Subnet", nil)
			}
			logger.Error().Err(err).Msg("error retrieving Site from DB by ID")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site with ID from VPC", nil)
		}

		if site.Status != cdbm.SiteStatusRegistered {
			logger.Warn().Msgf("The Site: %v where the Subnet is being created must be in Registered state in order to proceed", vpc.SiteID)
			return cutil.NewAPIError(http.StatusBadRequest, "The Site where the Subnet is being created must be in Registered state in order to proceed", nil)
		}

		derr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", tenant.ID, blockID)), nil)
		if errors.Is(derr, cdb.ErrXactAdvisoryLockFailed) {
			return cutil.NewAPIError(http.StatusConflict, "IPv4 block is being modified. Retry creating the Subnet", nil).WithRetryable(true)
		}
		if derr != nil {
			logger.Error().Err(derr).Msg("failed to acquire IP Block allocation lock")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to lock the IPv4 block for Subnet creation", nil)
		}
		// A full grant lives on the block itself. Read it under the same lock
		// as VPC Prefix allocations so a second request sees the first grant.
		filter := cdbm.IPBlockFilterInput{Statuses: []string{cdbm.IPBlockStatusReady}}
		filter.TenantAllocated(tenant.ID)
		ipv4Block, derr := cdbm.NewIPBlockDAO(csh.dbSession).GetOne(ctx, tx, blockID, filter, nil)
		if errors.Is(derr, cdb.ErrDoesNotExist) {
			return cutil.NewAPIError(http.StatusBadRequest, "Could not find a Ready, tenant-allocated IPv4 IP block specified by ipv4BlockId", nil)
		}
		if derr != nil {
			logger.Error().Err(derr).Str("blockID", blockID.String()).Msg("failed to retrieve IPv4 block for Subnet creation")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve IPv4 block for Subnet creation", nil)
		}
		if ipv4Block.ProtocolVersion != cdbm.IPBlockProtocolVersionV4 {
			return cutil.NewAPIError(http.StatusBadRequest, "ipv4BlockId must reference an IPv4 IP block for Subnet creation", nil)
		}
		if vpc.SiteID != ipv4Block.SiteID {
			return cutil.NewAPIError(http.StatusBadRequest, "IPv4 Block specified in request and VPC do not belong to the same Site", nil)
		}

		// Check for name uniqueness for the tenant, ie, Tenant cannot have another Subnet with same name at the Site
		// TODO consider doing this with an advisory lock for correctness
		sbs, _, err := sDAO.GetAll(ctx, tx, cdbm.SubnetFilterInput{Names: []string{apiRequest.Name}, SiteIDs: []uuid.UUID{vpc.SiteID}, TenantIDs: []uuid.UUID{tenant.ID}}, paginator.PageInput{Limit: cutil.GetPtr(1)}, nil)
		if err != nil {
			logger.Error().Err(err).Msg("db error checking for name uniqueness of tenant subnet")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create Subnet due to DB error", nil)
		}
		if len(sbs) != 0 {
			logger.Warn().Str("tenantId", tenant.ID.String()).Str("name", apiRequest.Name).Msg("subnet with same name already exists for tenant")
			return cutil.NewAPIError(http.StatusConflict, "A Subnet with specified name already exists for Tenant at this Site", validation.Errors{
				"id": errors.New(sbs[0].ID.String()),
			})
		}

		ipamStorage := ipam.NewIpamStorage(csh.dbSession.DB, tx.GetBunTx())
		childPrefix, derr := ipam.CreateChildIpamEntryForIPBlock(ctx, tx, csh.dbSession, ipamStorage, ipv4Block, apiRequest.PrefixLength)
		if derr != nil {
			// printing parent prefix usage to debug the child prefix failure
			parentPrefix, serr := ipamStorage.ReadPrefix(ctx, ipv4Block.Prefix, ipam.GetIpamNamespaceForIPBlock(ctx, ipv4Block.RoutingType, ipv4Block.InfrastructureProviderID.String(), ipv4Block.SiteID.String()))
			if serr == nil {
				logger.Info().Str("IP Block ID", ipv4Block.ID.String()).Str("IP Block Prefix", ipv4Block.Prefix).Msgf("%+v\n", parentPrefix.Usage())
			}

			logger.Warn().Err(derr).Msg("failed to create IPAM entry for subnet")
			return cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("Could not create IPAM entry for Subnet. Details: %s", derr.Error()), nil)
		}
		logger.Info().Str("childCidr", childPrefix.Cidr).Msg("created child cidr for subnet")

		// get the prefix and gateway IP addresses
		ipv4Prefix, _, derr := ipam.ParseCidrIntoPrefixAndBlockSize(childPrefix.Cidr)
		if derr != nil {
			logger.Warn().Err(derr).Msg("unable to parse cidr")
			return cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("Could not create IPAM entry for Subnet. Details: %s", derr.Error()), nil)
		}

		ipv4Gateway, derr := ipam.GetFirstIPFromCidr(childPrefix.Cidr)
		if derr != nil {
			logger.Warn().Err(derr).Msg("unable to get first ip in cidr")
			return cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("Could not create IPAM entry for Subnet. Details: %s", derr.Error()), nil)
		}

		// Create Subnet in DB
		subnet, derr = sDAO.Create(
			ctx, tx, cdbm.SubnetCreateInput{
				SubnetID:                   &subnetID,
				ControllerNetworkSegmentID: &subnetID,
				ClaimedVpcID:               vpc.GetSiteID(),
				Name:                       apiRequest.Name,
				Description:                apiRequest.Description,
				Org:                        org,
				SiteID:                     site.ID,
				VpcID:                      vpc.ID,
				TenantID:                   tenant.ID,
				RoutingType:                &ipv4Block.RoutingType,
				IPv4Prefix:                 &ipv4Prefix,
				IPv4Gateway:                &ipv4Gateway,
				IPv4BlockID:                &ipv4Block.ID,
				PrefixLength:               apiRequest.PrefixLength,
				Status:                     cdbm.SubnetStatusPending,
				CreatedBy:                  dbUser.ID,
			})
		if derr != nil {
			logger.Error().Err(derr).Msg("unable to create Subnet record in DB")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed creating subnet record", nil)
		}

		ssd, derr = cdbm.NewStatusDetailDAO(csh.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
			EntityID: subnetID.String(),
			Status:   cdbm.SubnetStatusPending,
			Message:  cutil.GetPtr("received subnet creation request, pending"),
		})
		if derr != nil {
			logger.Error().Err(derr).Msg("error creating Status Detail DB entry")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create Status Detail for Subnet", nil)
		}
		if ssd == nil {
			logger.Error().Msg("Status Detail DB entry not returned from Create")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to get new Status Detail for Subnet", nil)
		}

		// The client is lazy. Fail before committing the claim if its local
		// configuration is invalid, then dispatch only after the commit.
		stc, err = csh.scp.GetClientByID(site.ID)
		if err != nil {
			logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
		}

		return nil
	})
	if err != nil {
		if errors.Is(err, cdb.ErrTransactionCommit) {
			logger.Error().Err(err).Str("subnetID", subnetID.String()).Msg("failed to commit Subnet IPAM claim")
			return subnetClaimCommitError(subnetID, err).Send(c)
		}
		return common.HandleTxError(c, logger, err, "Failed to create Subnet, DB transaction error")
	}

	// The claim is already public. Even when this caller can prove it did not
	// dispatch, retire its UUID at Core before making the prefix reusable.
	responseID := validation.Errors{"id": errors.New(subnetID.String())}
	settleFailedCreate := func(code int, message string, undispatched bool) error {
		settleCtx, stop := context.WithTimeout(context.WithoutCancel(ctx), cutil.WorkflowContextNewAfterTimeout)
		defer stop()
		segment, settleErr := settleSubnetCreation(settleCtx, stc, subnet)
		if settleErr != nil {
			logger.Warn().Err(settleErr.Diagnosis()).Str("subnetID", subnetID.String()).Msg("failed to settle Subnet creation")
		} else if segment == nil {
			_, releaseErr := ipam.ReleaseSubnetClaim(settleCtx, csh.dbSession, subnet, cdbm.SubnetStatusPending)
			if releaseErr == nil {
				if undispatched {
					return cutil.NewAPIError(code, "Subnet creation did not start and this request holds no prefix. Retry creating the Subnet", nil).WithRetryable(true).Send(c)
				}
				return cutil.NewAPIErrorResponse(c, code, fmt.Sprintf("%s. The IPAM claim for Subnet %s was released", message, subnetID), responseID)
			}
			logger.Warn().Err(releaseErr).Str("subnetID", subnetID.String()).Msg("failed to release Subnet claim")
		} else {
			message = "Core confirmed that the matching Subnet exists on Site"
		}
		// Core can also report a matching live segment. Look up the original
		// request in each case, since POST would reserve a new ID.
		return cutil.NewAPIError(http.StatusServiceUnavailable, fmt.Sprintf("%s. Use GET on Subnet %s to check its state, or DELETE that ID to release its prefix", message, subnetID), responseID).
			WithRetryable(false).Send(c)
	}
	if ctx.Err() != nil {
		return settleFailedCreate(http.StatusGatewayTimeout, "Subnet creation was not dispatched", true)
	}

	// The Site can commit even if REST loses its reply. Inventory and DELETE
	// use this same subnet ID and claim to settle the original request.
	options := temporalClient.StartWorkflowOptions{
		ID:                       "subnet-create-" + subnetID.String(),
		WorkflowExecutionTimeout: cutil.WorkflowExecutionTimeout,
		TaskQueue:                queue.SiteTaskQueue,
	}
	we, err := stc.ExecuteWorkflow(ctx, options, "CreateSubnetV2", apiRequest.ToProto(subnet, vpc, DefaultReservedIPCount))
	if err != nil {
		logger.Error().Err(err).Str("subnetID", subnetID.String()).Msg("Subnet creation dispatch is unconfirmed")
		code := http.StatusInternalServerError
		if subnetWorkflowInterrupted(err) {
			code = http.StatusGatewayTimeout
		}
		return cutil.NewAPIError(code, fmt.Sprintf("Could not confirm that Subnet creation started on Site. Check Subnet %s for its current state", subnetID), responseID).WithRetryable(false).Send(c)
	}
	err = we.Get(ctx, nil)
	if err != nil {
		code, cause := common.UnwrapWorkflowError(err)
		if subnetRequestRejected(err) {
			return settleFailedCreate(code, fmt.Sprintf("Site rejected Subnet creation: %s", cause), false)
		}
		if subnetWorkflowInterrupted(err) {
			code = http.StatusGatewayTimeout
		}
		logger.Warn().Err(err).Str("subnetID", subnetID.String()).Msg("Subnet creation result is unconfirmed")
		return cutil.NewAPIError(code, fmt.Sprintf("Could not confirm Subnet creation on Site: %s. Check Subnet %s for its current state", cause, subnetID), responseID).WithRetryable(false).Send(c)
	}

	// create response
	apiInstance := model.NewAPISubnet(subnet, []cdbm.StatusDetail{*ssd}, nil)
	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusCreated, apiInstance)
}

// ~~~~~ GetAll Handler ~~~~~ //

// GetAllSubnetHandler is the API Handler for getting all Subnets
type GetAllSubnetHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewGetAllSubnetHandler initializes and returns a new handler for getting all Subnets
func NewGetAllSubnetHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) GetAllSubnetHandler {
	return GetAllSubnetHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Get all Subnets
// @Description Get all Subnets
// @Tags Subnet
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string false "Site ID"
// @Param vpcId query string true "ID of Vpc"
// @Param status query string false "Filter by status" e.g. 'Pending', 'Error'"
// @Param query query string false "Query input for full text search"
// @Param includeRelation query []string false "Related entities to include in response e.g. 'Site', 'Vpc', 'Tenant', 'IPv4Block', 'IPv6Block'" collectionFormat(multi)
// @Param includeUsageStats query boolean false "Subnet IPv4 usage (interface/instance-derived; same shape as IP Block usage)"
// @Param pageNumber query integer false "Page number of results returned"
// @Param pageSize query integer false "Number of results per page"
// @Param orderBy query string false "Order by field"
// @Success 200 {object} []model.APISubnet
// @Router /v2/org/{org}/nico/subnet [get]
func (gash GetAllSubnetHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Subnet", "GetAll", c)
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

	// Validate role, only Tenant Admins are allowed to interact with Subnet endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	// Validate paginantion request
	pageRequest := pagination.PageRequest{}
	err = c.Bind(&pageRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding pagination request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request pagination data", nil)
	}

	// Validate request attributes
	err = pageRequest.Validate(cdbm.SubnetOrderByFields)
	if err != nil {
		logger.Warn().Err(err).Msg("error validating pagination request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to validate pagination request data", err)
	}
	subnetFilter := cdbm.SubnetFilterInput{}

	// Validate the tenant for which this Subnet is being created
	tenant, err := common.GetTenantForOrg(ctx, nil, gash.dbSession, org)
	if err != nil {
		logger.Warn().Err(err).Msg("error getting tenant from org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error retrieving Tenant from org", nil)
	}
	subnetFilter.TenantIDs = []uuid.UUID{tenant.ID}

	// Get and validate includeRelation params
	qParams := c.QueryParams()
	qIncludeRelations, errMsg := common.GetAndValidateQueryRelations(qParams, cdbm.SubnetRelatedEntities)
	if errMsg != "" {
		logger.Warn().Msg(errMsg)
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, errMsg, nil)
	}

	includeUsageStats := false
	qius := c.QueryParam("includeUsageStats")
	if qius != "" {
		includeUsageStats, err = strconv.ParseBool(qius)
		if err != nil {
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid value specified for `includeUsageStats` query param", nil)
		}
	}
	queryIncludeRelations := slices.Clone(qIncludeRelations)
	if includeUsageStats && !slices.Contains(queryIncludeRelations, cdbm.IPv4BlockRelationName) {
		queryIncludeRelations = append(queryIncludeRelations, cdbm.IPv4BlockRelationName)
	}

	// Get site ID from query param
	var siteID *uuid.UUID
	siteIDStr := c.QueryParam("siteId")
	if siteIDStr != "" {
		site, err := common.GetSiteFromIDString(ctx, nil, siteIDStr, gash.dbSession)
		if err != nil {
			logger.Warn().Err(err).Msg("error getting site in request")
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to retrieve Site specified in query param, invalid ID or DB error", nil)
		}
		siteID = &site.ID

		// Check Site association with Tenant
		err = common.ValidateTenantSiteAccess(ctx, nil, gash.dbSession, tenant, site.ID)
		if err != nil {
			if err == cdb.ErrDoesNotExist {
				return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "Tenant does not have access to this Site", nil)
			}
			logger.Error().Err(err).Msg("error retrieving TenantSite from DB")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to determine Tenant access to Site, DB error", nil)
		}
		subnetFilter.SiteIDs = []uuid.UUID{*siteID}
	}

	// verify vpc if specified in query string
	qVpcID := c.QueryParam("vpcId")
	var vpcID *uuid.UUID
	if qVpcID != "" {
		vpc, err := common.GetVpcFromIDString(ctx, nil, qVpcID, nil, gash.dbSession)
		if err != nil {
			logger.Warn().Err(err).Msg("error getting vpc in request")
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not find VPC specified in request", nil)
		}
		if vpc.TenantID != tenant.ID {
			logger.Warn().Msg("tenant in vpc does not belong to tenant in org")
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Tenant for VPC in request does not match tenant in org", nil)
		}
		vpcID = &vpc.ID
		subnetFilter.VpcIDs = []uuid.UUID{*vpcID}
	}

	// Get query text for full text search from query param
	searchQuery := common.GetSearchQuery(c)
	if searchQuery != nil {
		cotel.SetAttribute(handlerSpan, attribute.String("query", *searchQuery))
		subnetFilter.SearchQuery = searchQuery
	}

	// Get status from query param
	var status *string

	statusQuery := c.QueryParam("status")
	if statusQuery != "" {
		cotel.SetAttribute(handlerSpan, attribute.String("status", statusQuery))
		_, ok := cdbm.SubnetStatusMap[statusQuery]
		if !ok {
			logger.Warn().Msgf("invalid value in status query: %v", statusQuery)
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Status value in query", nil)
		}
		status = &statusQuery
		subnetFilter.Statuses = []string{*status}
	}

	// Create response
	sDAO := cdbm.NewSubnetDAO(gash.dbSession)
	subnets, total, err := sDAO.GetAll(ctx, nil, subnetFilter, paginator.PageInput{
		Limit:   pageRequest.Limit,
		Offset:  pageRequest.Offset,
		OrderBy: pageRequest.OrderBy,
	}, queryIncludeRelations)
	if err != nil {
		logger.Error().Err(err).Msg("error getting subnets from db")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Subnets", nil)
	}

	sbusageMap := map[uuid.UUID]*cip.Usage{}
	if includeUsageStats {
		subnetsForUsage := make([]*cdbm.Subnet, 0, len(subnets))
		for i := range subnets {
			sn := &subnets[i]
			if sn.IPv4Block == nil {
				logger.Error().Str("subnetId", sn.ID.String()).Msg("Subnet missing IPv4 Block relation for usage stats")
				continue
			}
			subnetsForUsage = append(subnetsForUsage, sn)
		}
		if len(subnetsForUsage) > 0 {
			prefixUsageMap, serr := sDAO.GetPrefixUsage(ctx, nil, subnetsForUsage...)
			if serr != nil {
				logger.Error().Err(serr).Msg("error retrieving usage stats for Subnets")
			} else {
				for id, usage := range prefixUsageMap {
					sbusageMap[id] = usage
				}
			}
		}
	}

	// Get status details
	sdDAO := cdbm.NewStatusDetailDAO(gash.dbSession)

	sdEntityIDs := []string{}
	for _, sn := range subnets {
		sdEntityIDs = append(sdEntityIDs, sn.ID.String())
	}
	ssds, serr := sdDAO.GetRecentByEntityIDs(ctx, nil, sdEntityIDs, common.RECENT_STATUS_DETAIL_COUNT)
	if serr != nil {
		logger.Warn().Err(serr).Msg("error retrieving Status Details for Subnets from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to populate status history for Subnets", nil)
	}
	ssdMap := map[string][]cdbm.StatusDetail{}
	for _, ssd := range ssds {
		cssd := ssd
		ssdMap[ssd.EntityID] = append(ssdMap[ssd.EntityID], cssd)
	}

	// Create response
	apiSubnets := []*model.APISubnet{}

	// get status details
	for _, sn := range subnets {
		cursn := sn
		snusage := sbusageMap[sn.ID]
		apiSubnet := model.NewAPISubnet(&cursn, ssdMap[sn.ID.String()], snusage)
		apiSubnets = append(apiSubnets, apiSubnet)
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

	return c.JSON(http.StatusOK, apiSubnets)
}

// ~~~~~ Get Handler ~~~~~ //

// GetSubnetHandler is the API Handler for retrieving Subnet
type GetSubnetHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewGetSubnetHandler initializes and returns a new handler to retrieve Subnet
func NewGetSubnetHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) GetSubnetHandler {
	return GetSubnetHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Retrieve the Subnet
// @Description Retrieve the Subnet
// @Tags Subnet
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of Subnet"
// @Param includeRelation query []string false "Related entities to include in response e.g. 'Site', 'Vpc', 'Tenant', 'IPv4Block', 'IPv6Block'" collectionFormat(multi)
// @Param includeUsageStats query boolean false "Subnet IPv4 usage (interface/instance-derived; same shape as IP Block usage)"
// @Success 200 {object} model.APISubnet
// @Router /v2/org/{org}/nico/subnet/{id} [get]
func (gsh GetSubnetHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Subnet", "Get", c)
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

	// Validate role, only Tenant Admins are allowed to interact with Subnet endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	// Get and validate includeRelation params
	qParams := c.QueryParams()
	qIncludeRelations, errMsg := common.GetAndValidateQueryRelations(qParams, cdbm.SubnetRelatedEntities)
	if errMsg != "" {
		logger.Warn().Msg(errMsg)
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, errMsg, nil)
	}

	includeUsageStats := false
	qius := c.QueryParam("includeUsageStats")
	if qius != "" {
		includeUsageStats, err = strconv.ParseBool(qius)
		if err != nil {
			return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid value specified for `includeUsageStats` query param", nil)
		}
	}

	queryIncludeRelations := slices.Clone(qIncludeRelations)
	if includeUsageStats && !slices.Contains(queryIncludeRelations, cdbm.IPv4BlockRelationName) {
		queryIncludeRelations = append(queryIncludeRelations, cdbm.IPv4BlockRelationName)
	}

	// Get subnet ID from URL param
	sStrID := c.Param("id")

	cotel.SetAttribute(handlerSpan, attribute.String("subnet_id", sStrID))

	sID, err := uuid.Parse(sStrID)
	if err != nil {
		logger.Warn().Err(err).Msg("error parsing id in url into uuid")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Subnet ID in URL", nil)
	}

	sDAO := cdbm.NewSubnetDAO(gsh.dbSession)

	// Validate the tenant for which this Subnet is being updated
	tenant, err := common.GetTenantForOrg(ctx, nil, gsh.dbSession, org)
	if err != nil {
		logger.Warn().Err(err).Msg("error getting tenant from org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error retrieving Tenant from org", nil)
	}

	// Check that subnet exists
	subnet, err := sDAO.GetByID(ctx, nil, sID, queryIncludeRelations)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Subnet DB entity")
		if err == cdb.ErrDoesNotExist {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not retrieve Subnet to update", nil)
		}
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Could not retrieve Subnet to update", nil)
	}

	// verify tenant matches
	if tenant.ID != subnet.TenantID {
		logger.Warn().Msg("tenant in subnet does not belong to tenant in org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Tenant for subnet in request does not match tenant in org", nil)
	}

	// get status details for the response
	sdDAO := cdbm.NewStatusDetailDAO(gsh.dbSession)
	ssds, err := sdDAO.GetRecentByEntityIDs(ctx, nil, []string{subnet.ID.String()}, common.RECENT_STATUS_DETAIL_COUNT)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Status Details for subnet from DB")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Status Details for subnet", nil)
	}

	var sbusage *cip.Usage
	if includeUsageStats {
		if subnet.IPv4Block == nil {
			logger.Error().Str("subnetId", subnet.ID.String()).Msg("Subnet missing IPv4 Block relation for usage stats")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Usage Stats for Subnet", nil)
		}
		prefixUsageMap, err := sDAO.GetPrefixUsage(ctx, nil, subnet)
		if err != nil {
			logger.Error().Err(err).Msg("error retrieving usage stats for Subnet")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Usage Stats for Subnet", nil)
		}
		var ok bool
		sbusage, ok = prefixUsageMap[subnet.ID]
		if !ok {
			logger.Error().Str("subnetId", subnet.ID.String()).Msg("Subnet missing IPv4 prefix for usage stats")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Usage Stats for Subnet", nil)
		}
	}

	// Send response
	apiInstance := model.NewAPISubnet(subnet, ssds, sbusage)
	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusOK, apiInstance)
}

// ~~~~~ Update Handler ~~~~~ //

// UpdateSubnetHandler is the API Handler for updating a Subnet
type UpdateSubnetHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	cfg       *config.Config
}

// NewUpdateSubnetHandler initializes and returns a new handler for updating Subnet
func NewUpdateSubnetHandler(dbSession *cdb.Session, tc temporalClient.Client, cfg *config.Config) UpdateSubnetHandler {
	return UpdateSubnetHandler{
		dbSession: dbSession,
		tc:        tc,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Update an existing Subnet
// @Description Update an existing Subnet
// @Tags Subnet
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of Subnet"
// @Param message body model.APISubnetUpdateRequest true "Subnet update request"
// @Success 200 {object} model.APISubnet
// @Router /v2/org/{org}/nico/subnet/{id} [patch]
func (ush UpdateSubnetHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Subnet", "Update", c)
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

	// Validate role, only Tenant Admins are allowed to interact with Subnet endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	// Get subnet ID from URL param
	sStrID := c.Param("id")

	cotel.SetAttribute(handlerSpan, attribute.String("subnet_id", sStrID))

	sID, err := uuid.Parse(sStrID)
	if err != nil {
		logger.Warn().Err(err).Msg("error parsing id in url into uuid")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Subnet ID in URL", nil)
	}

	sDAO := cdbm.NewSubnetDAO(ush.dbSession)

	// Validate request
	// Bind request data to API model
	apiRequest := model.APISubnetUpdateRequest{}
	err = c.Bind(&apiRequest)
	if err != nil {
		logger.Warn().Err(err).Msg("error binding request data into API model")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to parse request data, potentially invalid structure", nil)
	}
	// Validate request attributes
	verr := apiRequest.Validate()
	if verr != nil {
		logger.Warn().Err(verr).Msg("error validating Subnet update request data")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Subnet update request data", verr)
	}

	// Validate the tenant for which this Subnet is being updated
	tenant, err := common.GetTenantForOrg(ctx, nil, ush.dbSession, org)
	if err != nil {
		logger.Warn().Err(err).Msg("error getting tenant from org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error retrieving Tenant from org", nil)
	}

	// Check that subnet exists
	subnet, err := sDAO.GetByID(ctx, nil, sID, nil)
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Subnet DB entity")
		if err == cdb.ErrDoesNotExist {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not retrieve Subnet to update", nil)
		}
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Could not retrieve Subnet to update", nil)
	}

	// verify tenant matches
	if tenant.ID != subnet.TenantID {
		logger.Warn().Msg("tenant in subnet does not belong to tenant in org")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Tenant for subnet in request does not match tenant in org", nil)
	}

	if apiRequest.Name != nil && *apiRequest.Name != subnet.Name {
		sbs, _, serr := sDAO.GetAll(ctx, nil, cdbm.SubnetFilterInput{ExcludeSubnetID: &sID, Names: []string{*apiRequest.Name}, SiteIDs: []uuid.UUID{subnet.SiteID}, TenantIDs: []uuid.UUID{tenant.ID}}, paginator.PageInput{Limit: cutil.GetPtr(1)}, nil)
		if serr != nil {
			logger.Error().Err(serr).Msg("db error checking for name uniqueness of tenant subnet")
			return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to create Subnet due to DB error", nil)
		}
		if len(sbs) != 0 {
			return cutil.NewAPIErrorResponse(c, http.StatusConflict, "Another Subnet with specified name already exists for Tenant", validation.Errors{
				"id": errors.New(sbs[0].ID.String()),
			})
		}
	}

	// Check the deletion status under the same lock that protects the metadata write.
	// A PATCH waiting behind a refused DELETE can proceed once the subnet is available again.
	subnet, err = cdb.WithTxResultOpts(ctx, ush.dbSession, &sql.TxOptions{Isolation: sql.LevelReadCommitted}, func(tx *cdb.Tx) (*cdbm.Subnet, error) {
		if subnet.ClaimedVpcID != nil {
			current, err := sDAO.GetByIDForUpdate(ctx, tx, sID)
			if errors.Is(err, cdb.ErrDoesNotExist) {
				return nil, cutil.NewAPIError(http.StatusNotFound, "Could not find Subnet to update", nil)
			}
			if err != nil {
				return nil, err
			}
			if current.Status == cdbm.SubnetStatusDeleting {
				return nil, cutil.NewAPIError(http.StatusConflict, "Subnet is being deleted and cannot be updated", nil)
			}
		}
		usubnet, derr := sDAO.Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: sID, Name: apiRequest.Name, Description: apiRequest.Description})
		if derr != nil {
			logger.Error().Err(derr).Msg("error updating Subnet in DB")
			return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to update Subnet", nil)
		}
		return usubnet, nil
	})
	if err != nil {
		return common.HandleTxError(c, logger, err, "Failed to update Subnet, DB transaction error")
	}

	// get status details for the response — best-effort, the PATCH has already
	// committed so a transient read failure here must not surface as 500.
	sdDAO := cdbm.NewStatusDetailDAO(ush.dbSession)
	ssds, _, err := sdDAO.GetAll(ctx, nil, cdbm.StatusDetailFilterInput{EntityIDs: []string{subnet.ID.String()}}, paginator.PageInput{Limit: cutil.GetPtr(pagination.MaxPageSize)})
	if err != nil {
		logger.Warn().Err(err).Msg("error retrieving Status Details for subnet after update commit")
		ssds = nil
	}

	// Send response
	apiInstance := model.NewAPISubnet(subnet, ssds, nil)
	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusOK, apiInstance)
}

// ~~~~~ Delete Handler ~~~~~ //

// DeleteSubnetHandler is the API Handler for deleting a Subnet
type DeleteSubnetHandler struct {
	dbSession *cdb.Session
	tc        temporalClient.Client
	scp       *sc.ClientPool
	cfg       *config.Config
}

// NewDeleteSubnetHandler initializes and returns a new handler for deleting Subnet
func NewDeleteSubnetHandler(dbSession *cdb.Session, tc temporalClient.Client, scp *sc.ClientPool, cfg *config.Config) DeleteSubnetHandler {
	return DeleteSubnetHandler{
		dbSession: dbSession,
		tc:        tc,
		scp:       scp,
		cfg:       cfg,
	}
}

// Handle godoc
// @Summary Delete an existing Subnet
// @Description Delete an existing Subnet
// @Tags Subnet
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param id path string true "ID of Subnet"
// @Success 202
// @Router /v2/org/{org}/nico/subnet/{id} [delete]
func (dsh DeleteSubnetHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("Subnet", "Delete", c)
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

	// Validate role, only Tenant Admins are allowed to interact with Subnet endpoints
	ok = auth.ValidateUserRoles(dbUser, org, nil, auth.TenantAdminRole)
	if !ok {
		logger.Warn().Msg("user does not have Tenant Admin role with org, access denied")
		return cutil.NewAPIErrorResponse(c, http.StatusForbidden, "User does not have Tenant Admin role with org", nil)
	}

	// Get subnet ID from URL param
	sStrID := c.Param("id")

	cotel.SetAttribute(handlerSpan, attribute.String("subnet_id", sStrID))

	sID, err := uuid.Parse(sStrID)
	if err != nil {
		logger.Warn().Err(err).Msg("error parsing id in url into uuid")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Invalid Subnet ID in URL", nil)
	}

	// Check that subnet exists
	sDAO := cdbm.NewSubnetDAO(dsh.dbSession)
	subnet, err := sDAO.GetByID(ctx, nil, sID, []string{cdbm.TenantRelationName, cdbm.SiteRelationName})
	if err != nil {
		logger.Error().Err(err).Msg("error retrieving Subnet DB entity")
		if err == cdb.ErrDoesNotExist {
			return cutil.NewAPIErrorResponse(c, http.StatusNotFound, "Could not find Subnet to delete", nil)
		}
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed not retrieve Subnet for deletion, DB error", nil)
	}

	if subnet.Tenant == nil {
		logger.Warn().Err(err).Msg("failed to retrieve Tenant details")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Tenant details", nil)
	}

	// Validate the tenant for which this Subnet is being updated
	if subnet.Tenant.Org != org {
		logger.Warn().Msg("org specified in request does not match org of Tenant associated with Subnet")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Org specified in request does not match org of Tenant associated with Subnet", nil)
	}

	// Verify that the Subnet is associated with a site and then that the site is
	// in a valid state.
	if subnet.Site == nil {
		logger.Error().Msg("failed to pull site data for Subnet")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve Site details for Subnet", nil)
	}

	// Verify if site is ready
	if subnet.Site.Status != cdbm.SiteStatusRegistered {
		logger.Warn().Str("Site ID", subnet.SiteID.String()).Msg("Site associated with Subnet must be in Registered state in order to proceed")
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Site associated with Subnet must be in Registered state in order to proceed", nil)
	}

	// Include interface admission and Site settlement in the same managed DELETE budget.
	if subnet.ClaimedVpcID != nil {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
		defer cancel()
	}
	apiErr := dsh.checkInterfaces(ctx, nil, subnet)
	if apiErr != nil {
		logger.Warn().Err(apiErr.Diagnosis()).Msg("cannot delete Subnet")
		return apiErr.Send(c)
	}

	stc, err := dsh.scp.GetClientByID(subnet.SiteID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}

	if subnet.ClaimedVpcID != nil {
		apiErr := dsh.deleteClaimed(ctx, stc, subnet)
		if apiErr != nil {
			logger.Warn().Err(apiErr.Diagnosis()).Str("subnetID", subnet.ID.String()).Msg("could not complete Subnet deletion")
			return apiErr.Send(c)
		}
		return c.JSON(http.StatusAccepted, model.NewAPIDeletionAcceptedResponse())
	}
	if subnet.IPv4BlockID == nil {
		logger.Error().Str("subnetID", subnet.ID.String()).Msg("cannot release Subnet without its IPv4 block")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Cannot delete Subnet because its IPv4 block is missing", nil)
	}

	sdDAO := cdbm.NewStatusDetailDAO(dsh.dbSession)

	// timeoutResp lets the closure signal a post-rollback handler — the
	// TerminateWorkflow call has to run after the closure returns so that
	// the DB tx unwinds before we make the second remote call. nil means
	// no timeout occurred and the normal flow continues.
	var timeoutResp func() error

	err = cdb.WithTx(ctx, dsh.dbSession, func(tx *cdb.Tx) error {
		// acquire an advisory lock on the parent IP block ID on which there could be contention
		// this lock is released when the transaction commits or rollsback
		derr := tx.TryAcquireAdvisoryLock(ctx, cdb.GetAdvisoryLockIDFromString(fmt.Sprintf("%s-%s", subnet.TenantID, *subnet.IPv4BlockID)), nil)
		if derr != nil {
			// TODO: Add a retry here
			logger.Error().Err(derr).Msg("Failed to acquire advisory lock on ipblock")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to delete Subnet, DB lock error", nil)
		}

		// Set Subnet status to Deleting
		status := cdbm.SubnetStatusDeleting
		statusMsg := "Subnet deletion successfully initiated on Site"
		_, derr = sDAO.Update(ctx, tx, cdbm.SubnetUpdateInput{SubnetId: subnet.ID, Status: &status})
		if derr != nil {
			logger.Error().Err(derr).Msg("error setting Subnet status to deleting")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to update Subnet status, DB error", nil)
		}

		_, derr = sdDAO.Create(ctx, tx, cdbm.StatusDetailCreateInput{EntityID: subnet.ID.String(), Status: status, Message: &statusMsg})
		if derr != nil {
			logger.Error().Err(derr).Msg("error creating Status Detail for Subnet")
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to create Subnet status detail, DB error", nil)
		}

		// A late Site success must still be able to commit the legacy SQL
		// transaction under its original request context.
		wfCtx, cancel := context.WithTimeout(ctx, cutil.WorkflowContextTimeout)
		defer cancel()
		we, wferr := startSubnetDelete(wfCtx, stc, subnet)
		if wferr != nil {
			logger.Error().Err(wferr).Msg("failed to synchronously start Temporal workflow to delete Subnet")
			return cutil.NewAPIError(http.StatusInternalServerError, fmt.Sprintf("Failed to start sync workflow to delete Subnet on Site: %s", wferr), nil)
		}

		wid := we.GetID()
		logger.Info().Str("Workflow ID", wid).Msg("executed synchronous delete Subnet workflow")

		// Execute the workflow synchronously
		wferr = we.Get(wfCtx, nil)
		// Handle skippable errors
		if wferr != nil {
			// If this was a 404 back from NICo, we can treat the object as already having been deleted and allow things to proceed.
			var applicationErr *tp.ApplicationError
			if errors.As(wferr, &applicationErr) && slices.Contains(swe.ObjectNotFoundErrTypes(), applicationErr.Type()) {
				logger.Warn().Msg(swe.ErrTypeNICoObjectNotFound + " received from Site")
				// Reset error to nil
				wferr = nil
			}
		}

		// Check if err is still nil now that we've handled any skippable errors.
		if wferr != nil {
			var timeoutErr *tp.TimeoutError
			if errors.As(wferr, &timeoutErr) || errors.Is(wferr, context.DeadlineExceeded) || wfCtx.Err() != nil {
				logger.Error().Err(wferr).Msg("failed to delete Subnet, timeout occurred executing workflow on Site.")
				timeoutCause := wferr
				timeoutResp = func() error {
					return common.TerminateWorkflowOnTimeOut(c, logger, stc, wid, timeoutCause, "Subnet", "DeleteSubnetV2")
				}
				return cutil.NewAPIError(http.StatusInternalServerError, "Subnet delete workflow timed out", nil)
			}

			code, uwerr := common.UnwrapWorkflowError(wferr)
			logger.Error().Err(uwerr).Msg("failed to synchronously execute Temporal workflow to delete Subnet")
			return cutil.NewAPIError(code, fmt.Sprintf("Failed to execute sync workflow to delete Subnet on Site: %s", uwerr), nil)
		}

		logger.Info().Str("Workflow ID", wid).Msg("completed synchronous delete Subnet workflow")
		return nil
	})
	// The wrapping `if err != nil` ensures real tx-helper errors (commit /
	// rollback failures that wrap into something other than the cutil.APIError
	// marker we returned for the timeout case) are surfaced via HandleTxError,
	// while the timeout-case APIError falls through to the timeoutResp call.
	if err != nil {
		var apiErr *cutil.APIError
		if !errors.As(err, &apiErr) || timeoutResp == nil {
			return common.HandleTxError(c, logger, err, "Failed to delete Subnet, DB transaction error")
		}
	}
	if timeoutResp != nil {
		return timeoutResp()
	}

	// Create response
	logger.Info().Msg("finishing API handler")
	return c.JSON(http.StatusAccepted, model.NewAPIDeletionAcceptedResponse())
}

// startSubnetDelete always addresses the same Site segment and workflow ID.
// Managed retries join an active run when the first caller loses its reply.
func startSubnetDelete(ctx context.Context, stc temporalClient.Client, subnet *cdbm.Subnet) (temporalClient.WorkflowRun, error) {
	options := temporalClient.StartWorkflowOptions{ID: "subnet-delete-" + subnet.ID.String(), TaskQueue: queue.SiteTaskQueue}
	if subnet.ClaimedVpcID != nil {
		options.WorkflowIDConflictPolicy = temporalEnums.WORKFLOW_ID_CONFLICT_POLICY_USE_EXISTING
		options.WorkflowExecutionTimeout = cutil.WorkflowExecutionTimeout
	}
	request := &corev1.NetworkSegmentDeletionRequest{Id: &corev1.NetworkSegmentId{Value: subnet.GetSiteID().String()}}
	return stc.ExecuteWorkflow(ctx, options, "DeleteSubnetV2", request)
}

// checkInterfaces prevents a delete from consuming a subnet still used by an Instance.
func (dsh DeleteSubnetHandler) checkInterfaces(ctx context.Context, tx *cdb.Tx, subnet *cdbm.Subnet) *cutil.APIError {
	inUse, err := cdbm.NewInterfaceDAO(dsh.dbSession).ExistsForSubnet(ctx, tx, subnet.ID)
	if err != nil {
		if subnet.ClaimedVpcID != nil && ctx.Err() != nil {
			return cutil.NewAPIError(http.StatusGatewayTimeout, "Could not check Subnet interfaces in time. Retry deletion of the same Subnet", nil).WithCause(err).WithRetryable(true)
		}
		return cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Interfaces for Subnet, DB error", nil).WithCause(err)
	}
	if inUse {
		return cutil.NewAPIError(http.StatusBadRequest, "Subnet is being used by one or more Instances and cannot be deleted", nil)
	}
	return nil
}

// subnetWorkflowInterrupted distinguishes a lost workflow or RPC result from a
// definite Site refusal, even when a timeout carries an earlier activity error.
func subnetWorkflowInterrupted(err error) bool {
	var activityTimeout *tp.TimeoutError
	var rpcTimeout *serviceerror.DeadlineExceeded
	return errors.As(err, &activityTimeout) || errors.As(err, &rpcTimeout) ||
		tp.IsCanceledError(err) || errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded)
}

// subnetClaimCommitError distinguishes a completed rollback from a lost commit
// acknowledgement. A cancelled context alone cannot say whether the claim exists.
func subnetClaimCommitError(id uuid.UUID, err error) *cutil.APIError {
	if errors.Is(err, sql.ErrTxDone) {
		return cutil.NewAPIError(http.StatusGatewayTimeout, "The subnet claim was rolled back before Site creation. Retry creating the Subnet", nil).WithRetryable(true)
	}
	return cutil.NewAPIError(http.StatusInternalServerError, fmt.Sprintf("Could not confirm the IPAM claim for Subnet %s. Check this ID before trying again", id), validation.Errors{"id": errors.New(id.String())}).WithRetryable(false)
}

// subnetRequestRejected recognizes the Site activity errors that precede a mutation.
func subnetRequestRejected(err error) bool {
	if subnetWorkflowInterrupted(err) {
		return false
	}
	var app *tp.ApplicationError
	if !errors.As(err, &app) {
		return false
	}
	switch app.Type() {
	case swe.ErrTypeInvalidRequest, swe.ErrTypeNICoInvalidArgument, swe.ErrTypeCarbideInvalidArgument,
		swe.ErrTypeNICoObjectNotFound, swe.ErrTypeCarbideObjectNotFound, swe.ErrTypeNICoDenied, swe.ErrTypeCarbideDenied,
		swe.ErrTypeNICoFailedPrecondition, swe.ErrTypeCarbideFailedPrecondition, swe.ErrTypeNICoResourceExhausted:
		return true
	}
	return false
}

// settleSubnetCreation reserves the original ID against delayed creates. A nil
// segment and nil error mean Core confirmed that the claimed segment is absent.
func settleSubnetCreation(ctx context.Context, stc temporalClient.Client, subnet *cdbm.Subnet) (*corev1.NetworkSegment, *cutil.APIError) {
	request, err := subnet.CancelNetworkSegmentCreationRequest()
	if err != nil {
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Cannot settle Subnet creation without its saved Site VPC and prefix", nil).WithCause(err)
	}
	var result corev1.CancelNetworkSegmentCreationResponse
	apiErr := common.ExecuteCoreGRPC(ctx, stc, corev1.Forge_CancelNetworkSegmentCreation_FullMethodName, request, &result, "")
	if apiErr != nil {
		// The REST subnet exists. A missing Site result or Temporal workflow
		// cannot confirm cancellation and must leave the claim in place.
		var missingWorkflow *serviceerror.NotFound
		var missingNamespace *serviceerror.NamespaceNotFound
		if apiErr.Code == http.StatusNotFound || errors.As(apiErr, &missingWorkflow) || errors.As(apiErr, &missingNamespace) {
			return nil, cutil.NewAPIError(http.StatusServiceUnavailable, "Site could not confirm Subnet cancellation. Retry deletion of the same Subnet", nil).
				WithCause(apiErr).WithRetryable(true)
		}
		return nil, apiErr
	}
	if result.GetCancelled() != nil {
		return nil, nil
	}
	segment := result.GetCreatedSegment()
	if segment == nil {
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Core did not confirm Subnet creation or cancellation", nil)
	}
	err = subnet.ValidateSiteSegment(segment)
	if err != nil {
		return nil, cutil.NewAPIError(http.StatusConflict, "Core segment does not match the saved Subnet claim", nil).WithCause(err)
	}
	return segment, nil
}

// deleteClaimed fences creation and records Deleting before it sends the Site
// delete. A caller can retry the same ID after a lost reply. Inventory returns
// the prefix once it confirms removal.
func (dsh DeleteSubnetHandler) deleteClaimed(ctx context.Context, stc temporalClient.Client, subnet *cdbm.Subnet) *cutil.APIError {
	// Reserve time after the ordinary Site call for checking a late refusal
	// and committing the resulting subnet status.
	deadline, _ := ctx.Deadline()
	reserve := min(cutil.WorkflowContextNewAfterTimeout, time.Until(deadline)/2)
	siteDeadline := deadline.Add(-reserve)
	siteCtx, cancel := context.WithDeadline(ctx, siteDeadline)
	defer cancel()
	segment, apiErr := settleSubnetCreation(siteCtx, stc, subnet)
	if apiErr != nil {
		return retryTransientSubnetDelete(apiErr, apiErr.Code)
	}
	if segment == nil && subnet.Status != cdbm.SubnetStatusDeleting {
		_, err := ipam.ReleaseSubnetClaim(ctx, dsh.dbSession, subnet, subnet.Status)
		switch {
		case errors.Is(err, ipam.ErrSubnetInUse):
			return cutil.NewAPIError(http.StatusBadRequest, "Subnet is being used by one or more Instances and cannot be deleted", nil).WithCause(err)
		case errors.Is(err, ipam.ErrSubnetStatusChanged), errors.Is(err, cdb.ErrXactAdvisoryLockFailed):
			return cutil.NewAPIError(http.StatusConflict, "Subnet is being updated. Retry deletion of the same Subnet", nil).WithCause(err).WithRetryable(true)
		case errors.Is(err, cdbm.ErrSubnetCreationConflict):
			return cutil.NewAPIError(http.StatusConflict, "Subnet claim changed during deletion", nil).WithCause(err)
		}
		if err != nil {
			if ctx.Err() != nil {
				return cutil.NewAPIError(http.StatusGatewayTimeout, "Could not confirm release of the Subnet claim. Retry deletion of the same Subnet", nil).WithCause(err).WithRetryable(true)
			}
			return cutil.NewAPIError(http.StatusInternalServerError, "Failed to release the Subnet claim", nil).WithCause(err)
		}
		return nil
	}

	draining := segment != nil && subnetDraining(segment)
	withLockedClaim := func(action func(*cdb.Tx, *cdbm.Subnet) error) *cutil.APIError {
		// A newly committed interface must be visible after acquiring the row lock.
		err := cdb.WithTxOpts(ctx, dsh.dbSession, &sql.TxOptions{Isolation: sql.LevelReadCommitted}, func(tx *cdb.Tx) error {
			current, err := cdbm.NewSubnetDAO(dsh.dbSession).GetByIDForUpdate(ctx, tx, subnet.ID)
			if err != nil {
				return err
			}
			if current.SiteID != subnet.SiteID || current.TenantID != subnet.TenantID {
				return cdbm.ErrSubnetCreationConflict
			}
			if segment == nil {
				return action(tx, current)
			}
			err = current.ValidateSiteSegment(segment)
			if err != nil {
				return err
			}
			// Record a confirmed Site drain even if a cloud interface arrived
			// during settlement. Release still checks that interface before
			// returning the prefix to IPAM.
			if !draining {
				apiErr := dsh.checkInterfaces(ctx, tx, current)
				if apiErr != nil {
					return apiErr
				}
			}
			return action(tx, current)
		})
		if err == nil {
			return nil
		}
		var response *cutil.APIError
		switch {
		case errors.As(err, &response):
			return response
		case errors.Is(err, cdb.ErrDoesNotExist):
			if segment == nil {
				return nil
			}
			return cutil.NewAPIError(http.StatusNotFound, "Could not find Subnet to delete", nil)
		case errors.Is(err, cdbm.ErrSubnetCreationConflict):
			return cutil.NewAPIError(http.StatusConflict, "Subnet claim changed during deletion", nil).WithCause(err)
		case ctx.Err() != nil:
			return cutil.NewAPIError(http.StatusGatewayTimeout, "Could not confirm Subnet deletion. Retry deletion of the same Subnet", nil).WithCause(err).WithRetryable(true)
		default:
			return cutil.NewAPIError(http.StatusInternalServerError, fmt.Sprintf("Could not confirm deletion of Subnet %s. Retry deletion of the same Subnet", subnet.ID), nil).WithCause(err)
		}
	}
	if segment == nil {
		// Let a concurrent Site refusal finish restoring the subnet before
		// deferring cleanup to inventory, which only releases Deleting claims.
		return withLockedClaim(func(_ *cdb.Tx, current *cdbm.Subnet) error {
			if current.Status != cdbm.SubnetStatusDeleting {
				return cutil.NewAPIError(http.StatusConflict, "Subnet changed during deletion. Retry deletion of the same Subnet", nil).WithRetryable(true)
			}
			return nil
		})
	}
	// Commit Deleting before calling Site so losing this process cannot admit
	// another interface. Each retry advances the managed row's version, even
	// when the status is already Deleting.
	var attempt *cdbm.Subnet
	var firstAttempt bool
	apiErr = withLockedClaim(func(tx *cdb.Tx, current *cdbm.Subnet) error {
		firstAttempt = current.Status != cdbm.SubnetStatusDeleting
		if draining && !firstAttempt {
			return nil
		}
		if !draining && subnet.Status == cdbm.SubnetStatusDeleting && firstAttempt {
			return cutil.NewAPIError(http.StatusConflict, "Subnet changed before Site deletion started. Retry deletion of the same Subnet", nil).WithRetryable(true)
		}
		if !draining && (siteCtx.Err() != nil || !time.Now().Before(siteDeadline)) {
			return cutil.NewAPIError(http.StatusGatewayTimeout, "This Subnet deletion attempt did not start. Retry deletion of the same Subnet", nil).WithCause(siteCtx.Err()).WithRetryable(true)
		}
		var err error
		if firstAttempt {
			attempt, err = dsh.saveDeleteStatus(ctx, tx, current.ID, cdbm.SubnetStatusDeleting, "Subnet deletion requested")
		} else {
			attempt, err = cdbm.NewSubnetDAO(dsh.dbSession).Update(ctx, tx, cdbm.SubnetUpdateInput{
				SubnetId: current.ID, Status: cutil.GetPtr(cdbm.SubnetStatusDeleting),
			})
		}
		return err
	})
	if apiErr != nil || draining {
		return apiErr
	}

	// A caller can lose the row lock between committing intent and dispatch.
	// Only the attempt that still owns this version may call Site.
	var refusal *cutil.APIError
	apiErr = withLockedClaim(func(tx *cdb.Tx, current *cdbm.Subnet) error {
		if current.Status != cdbm.SubnetStatusDeleting || !current.Updated.Equal(attempt.Updated) {
			return cutil.NewAPIError(http.StatusConflict, "Subnet changed before Site deletion started. Retry deletion of the same Subnet", nil).WithRetryable(true)
		}
		run, err := startSubnetDelete(siteCtx, stc, current)
		if err != nil {
			failure := cutil.NewAPIError(http.StatusServiceUnavailable, "Could not confirm that Site deletion started. Retry deletion of the same Subnet", nil).WithCause(err)
			switch serviceerror.ToStatus(err).Code() {
			case codes.DeadlineExceeded:
				failure.Code = http.StatusGatewayTimeout
				return failure.WithRetryable(true)
			case codes.Unavailable, codes.Canceled:
				return failure.WithRetryable(true)
			}
			return failure
		}
		err = run.Get(siteCtx, nil)
		if err == nil {
			return nil
		}
		code, cause := common.UnwrapWorkflowError(err)
		if !subnetRequestRejected(err) {
			if siteCtx.Err() != nil || subnetWorkflowInterrupted(err) {
				code = http.StatusGatewayTimeout
			}
			failure := cutil.NewAPIError(code, fmt.Sprintf("Could not complete deletion on Site: %s. Retry deletion of the same Subnet", cause), nil).WithCause(err)
			return retryTransientSubnetDelete(failure, code)
		}
		var app *tp.ApplicationError
		if errors.As(err, &app) && slices.Contains(swe.ObjectNotFoundErrTypes(), app.Type()) {
			return nil
		}

		// A prior unacknowledged call may have succeeded. Give the fresh Core
		// lookup part of the reserve, leaving the other half for the commit.
		refreshCtx, stopRefresh := context.WithDeadline(ctx, deadline.Add(-reserve/2))
		defer stopRefresh()
		live, refreshErr := settleSubnetCreation(refreshCtx, stc, current)
		if refreshErr != nil {
			failure := cutil.NewAPIError(http.StatusServiceUnavailable, "Site rejected deletion but the Subnet state could not be confirmed. Retry deletion of the same Subnet", nil).WithCause(refreshErr)
			return retryTransientSubnetDelete(failure, refreshErr.Code)
		}
		if live == nil || subnetDraining(live) {
			return nil
		}
		if !firstAttempt {
			// Core can still receive an earlier DELETE after this lookup. Keep
			// blocking interfaces until the caller clears the refusal and retries.
			return cutil.NewAPIError(code, fmt.Sprintf("Site rejected this Subnet deletion attempt: %s. An earlier deletion is unconfirmed. Resolve the reported cause and retry deletion of the same Subnet", cause), nil).WithCause(err)
		}
		// The exact segment exists, but a missing lifecycle status cannot establish
		// that it is ready for interfaces. Inventory can publish its readiness later.
		state := cdbm.SubnetStatusPending
		if live.Status != nil {
			state, _ = cdbm.SubnetStatusFromCore(live.Status)
		}
		refusal = cutil.NewAPIError(code, fmt.Sprintf("Site rejected Subnet deletion: %s", cause), nil).WithCause(err)
		_, err = dsh.saveDeleteStatus(ctx, tx, current.ID, state, "Site rejected Subnet deletion")
		return err
	})
	if apiErr != nil {
		return apiErr
	}
	return refusal
}

// A managed DELETE retries the original ID. Check the underlying status because
// an inconclusive lookup can wrap a permanent Site refusal in a 503 response.
func retryTransientSubnetDelete(response *cutil.APIError, causeStatus int) *cutil.APIError {
	if causeStatus == http.StatusServiceUnavailable || causeStatus == http.StatusGatewayTimeout {
		return response.WithRetryable(true)
	}
	return response
}

// subnetDraining includes a committed Core tombstone even before the controller
// advances. Core's segment projection reports that row as TERMINATING.
func subnetDraining(segment *corev1.NetworkSegment) bool {
	state, _ := cdbm.SubnetStatusFromCore(segment.GetStatus())
	return state == cdbm.SubnetStatusDeleting || state == cdbm.SubnetStatusDeleted
}

// saveDeleteStatus writes the status and its public history in the caller's transaction.
// The caller holds the subnet lock and has confirmed its identity with the Site.
func (dsh DeleteSubnetHandler) saveDeleteStatus(ctx context.Context, tx *cdb.Tx, id uuid.UUID, status, message string) (*cdbm.Subnet, error) {
	saved, err := cdbm.NewSubnetDAO(dsh.dbSession).Update(ctx, tx, cdbm.SubnetUpdateInput{
		SubnetId: id, Status: &status, IsMissingOnSite: cutil.GetPtr(false),
	})
	if err != nil {
		return nil, err
	}
	_, err = cdbm.NewStatusDetailDAO(dsh.dbSession).Create(ctx, tx, cdbm.StatusDetailCreateInput{
		EntityID: id.String(), Status: status, Message: &message,
	})
	return saved, err
}
