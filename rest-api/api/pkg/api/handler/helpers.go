// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"slices"
	"strconv"
	"unicode/utf8"

	"github.com/google/uuid"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	tClient "go.temporal.io/sdk/client"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
)

// prepareProviderSiteHandler validates Provider Admin access and Site ownership
func prepareProviderSiteHandler(
	ctx context.Context,
	dbSession *cdb.Session,
	dbUser *cdbm.User,
	org string,
	siteIDStr string,
	logger zerolog.Logger,
) (*cdbm.Site, *cutil.APIError) {
	if dbUser == nil {
		logger.Error().Msg("invalid User object found in request context")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}

	ok, err := auth.ValidateOrgMembership(dbUser, org)
	if !ok {
		if err != nil {
			logger.Error().Err(err).Msg("error validating org membership for User in request")
		} else {
			logger.Warn().Msg("could not validate org membership for user, access denied")
		}
		return nil, cutil.NewAPIError(http.StatusForbidden, fmt.Sprintf("Failed to validate membership for org: %s", org), nil)
	}

	if !auth.ValidateUserRoles(dbUser, org, nil, auth.ProviderAdminRole) {
		logger.Warn().Msg("user does not have Provider Admin role, access denied")
		return nil, cutil.NewAPIError(http.StatusForbidden, "User does not have Provider Admin role with org", nil)
	}

	infrastructureProvider, err := common.GetInfrastructureProviderForOrg(ctx, nil, dbSession, org)
	if err != nil {
		if errors.Is(err, common.ErrOrgInstrastructureProviderNotFound) {
			logger.Warn().Err(err).Msg("infrastructure provider not found for org")
			return nil, cutil.NewAPIError(http.StatusBadRequest, "Failed to retrieve Infrastructure Provider for org", nil)
		}
		logger.Error().Err(err).Msg("error getting infrastructure provider for org")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Infrastructure Provider for org", nil)
	}

	site, err := common.GetSiteFromIDString(ctx, nil, siteIDStr, dbSession)
	if err != nil {
		switch {
		case errors.Is(err, common.ErrInvalidID):
			return nil, cutil.NewAPIError(http.StatusBadRequest, "Failed to validate Site specified in request: invalid ID", nil)
		case errors.Is(err, cdb.ErrDoesNotExist):
			return nil, cutil.NewAPIError(http.StatusBadRequest, "Site specified in request does not exist", nil)
		default:
			logger.Error().Err(err).Msg("error retrieving Site from DB")
			return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site specified in request due to DB error", nil)
		}
	}

	if site.InfrastructureProviderID != infrastructureProvider.ID {
		return nil, cutil.NewAPIError(http.StatusForbidden, "Site specified in request doesn't belong to current org's Provider", nil)
	}

	return site, nil
}

// getSiteTemporalClient retrieves a Site's Temporal client and maps lookup
// failures to an API error. Callers must validate access to the Site first.
func getSiteTemporalClient(
	scp *sc.ClientPool,
	siteID uuid.UUID,
	logger zerolog.Logger,
) (tClient.Client, *cutil.APIError) {
	stc, err := scp.GetClientByID(siteID)
	if err != nil {
		logger.Error().Err(err).Msg("failed to retrieve Temporal client for Site")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve client for Site", nil)
	}

	return stc, nil
}

// prepareFlowHandler validates Provider Admin access to a Site, requires Flow,
// and retrieves the Site's Temporal client.
func prepareFlowHandler(
	ctx context.Context,
	dbSession *cdb.Session,
	scp *sc.ClientPool,
	dbUser *cdbm.User,
	org string,
	siteIDStr string,
	logger zerolog.Logger,
) (*cdbm.Site, tClient.Client, *cutil.APIError) {
	site, apiErr := prepareProviderSiteHandler(ctx, dbSession, dbUser, org, siteIDStr, logger)
	if apiErr != nil {
		return nil, nil, apiErr
	}

	if site.Config == nil || !site.Config.Flow {
		logger.Warn().Msg("site does not have NICo Flow enabled")
		return nil, nil, cutil.NewAPIError(http.StatusPreconditionFailed, "Site does not have NICo Flow enabled", nil)
	}

	stc, apiErr := getSiteTemporalClient(scp, site.ID, logger)
	if apiErr != nil {
		return nil, nil, apiErr
	}

	return site, stc, nil
}

// hashWorkflowRequest hashes a request for workflow identity and maps serialization
// failures to a safe API error.
func hashWorkflowRequest(logger zerolog.Logger, request any) (string, *cutil.APIError) {
	hash, err := common.RequestSHA256(request)
	if err != nil {
		logger.Error().Err(err).Msg("failed to hash workflow request")
		return "", cutil.NewAPIError(http.StatusInternalServerError, "Failed to prepare workflow request", nil).WithCause(err)
	}

	return hash, nil
}

// convertProtoResponse converts a protobuf response into a REST model.
// Conversion failures are logged and returned as safe API errors.
func convertProtoResponse[T any](
	logger zerolog.Logger,
	target interface{ FromProto(T) error },
	source T,
) *cutil.APIError {
	err := target.FromProto(source)
	if err != nil {
		logger.Error().Err(err).Msg("failed to render API response")
		return cutil.NewAPIError(http.StatusInternalServerError, "Failed to render API response", nil).WithCause(err)
	}

	return nil
}

// decodedPathParam decodes a parameter only when Echo routed from RawPath.
// Parameters routed from Path are already decoded and may contain literal percent escapes.
func decodedPathParam(c echo.Context, name string) (string, error) {
	value := c.Param(name)
	if c.Request().URL.RawPath != "" {
		return url.PathUnescape(value)
	}
	return value, nil
}

// siteIDFromQuery extracts siteId and maps malformed query syntax to HTTP 400.
// Site validation is left to the preparation helper.
func siteIDFromQuery(c echo.Context) (string, *cutil.APIError) {
	params, err := url.ParseQuery(c.Request().URL.RawQuery)
	if err != nil {
		return "", cutil.NewAPIError(http.StatusBadRequest, "failed to parse request query", nil)
	}

	return params.Get("siteId"), nil
}

// validateQueryParams checks raw query syntax and the allowed parameters.
// Without models, no query parameters are allowed.
func validateQueryParams(c echo.Context, models ...any) error {
	// Echo's QueryParams discards parsing errors and can silently drop filters.
	params, err := url.ParseQuery(c.Request().URL.RawQuery)
	if err != nil {
		return fmt.Errorf("failed to parse request query")
	}

	return common.ValidateKnownQueryParams(params, models...)
}

// validateBodyRequest rejects query parameters, runs optional handler-specific
// validation, and validates the decoded body, in that order. Validation failures
// become HTTP 400 API errors; the caller owns sending the response.
func validateBodyRequest(
	c echo.Context,
	body interface{ Validate() error },
	extraValidation func() error,
) *cutil.APIError {
	err := validateQueryParams(c)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, err.Error(), nil)
	}

	if extraValidation != nil {
		err = extraValidation()
		if err != nil {
			return cutil.NewAPIError(http.StatusBadRequest, err.Error(), nil)
		}
	}

	err = body.Validate()
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, err.Error(), nil)
	}

	return nil
}

// bindAndValidateQueryRequest binds and validates a query DTO and optional pagination.
// The first allowed order is the default; no allowed orders disables sorting.
// A nil page disables pagination. The caller owns sending the error response
// and any additional endpoint-specific validation.
func bindAndValidateQueryRequest(
	c echo.Context,
	query interface{ Validate() error },
	page *pagination.PageRequest,
	allowedOrders ...string,
) *cutil.APIError {
	models := []any{query}
	if page != nil {
		models = append(models, page)
	}

	err := validateQueryParams(c, models...)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, err.Error(), nil)
	}

	binder := new(echo.DefaultBinder)
	err = binder.BindQueryParams(c, query)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, "failed to parse request query", nil)
	}

	err = query.Validate()
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, err.Error(), nil)
	}

	if page == nil {
		return nil
	}

	err = binder.BindQueryParams(c, page)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, "failed to parse pagination", nil)
	}

	if (page.PageNumber != nil && *page.PageNumber == 0) ||
		(page.PageSize != nil && *page.PageSize == 0) {
		return cutil.NewAPIError(http.StatusBadRequest, "pageNumber and pageSize must be greater than zero", nil)
	}

	if page.OrderByStr == nil && len(allowedOrders) > 0 {
		page.OrderByStr = cutil.GetPtr(allowedOrders[0])
	}

	var orderFields []string
	if page.OrderByStr != nil {
		if !slices.Contains(allowedOrders, *page.OrderByStr) {
			return cutil.NewAPIError(http.StatusBadRequest, "unsupported orderBy", nil)
		}

		var order cdbp.OrderBy
		err = order.FromAPIRequest(*page.OrderByStr)
		if err != nil {
			return cutil.NewAPIError(http.StatusBadRequest, "unsupported orderBy", nil)
		}

		orderFields = []string{order.Field}
	}

	err = page.Validate(orderFields)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, err.Error(), nil)
	}

	return nil
}

// decodeJSONRequest rejects unknown fields, multiple values, and malformed
// Unicode before decoding can replace invalid text with U+FFFD.
func decodeJSONRequest(c echo.Context, body any) error {
	decoder := json.NewDecoder(c.Request().Body)
	// RawMessage preserves the original string bytes and validates JSON syntax.
	// Reading through the request body retains middleware-enforced size limits.
	var raw json.RawMessage
	err := decoder.Decode(&raw)
	if err != nil {
		return err
	}
	if !utf8.Valid(raw) {
		return fmt.Errorf("request body must contain valid UTF-8")
	}

	// In syntactically valid JSON, backslashes only occur in string escapes.
	// Advance by escape widths so literal backslashes are not reinterpreted.
	for i := 0; i < len(raw); i++ {
		if raw[i] != '\\' {
			continue
		}
		i++
		if raw[i] != 'u' {
			continue
		}
		code, err := strconv.ParseUint(string(raw[i+1:i+5]), 16, 16)
		if err != nil {
			return fmt.Errorf("invalid JSON Unicode escape: %w", err)
		}
		i += 4
		if code < 0xD800 || code > 0xDFFF {
			continue
		}
		// A high surrogate must be followed immediately by a low surrogate.
		if code >= 0xDC00 || len(raw)-i < 7 || raw[i+1] != '\\' || raw[i+2] != 'u' {
			return fmt.Errorf("request body contains an unpaired Unicode surrogate")
		}
		low, err := strconv.ParseUint(string(raw[i+3:i+7]), 16, 16)
		if err != nil || low < 0xDC00 || low > 0xDFFF {
			return fmt.Errorf("request body contains an unpaired Unicode surrogate")
		}
		i += 6
	}

	err = decoder.Decode(&struct{}{})
	if err != io.EOF {
		return fmt.Errorf("request body must contain one JSON object")
	}
	decoder = json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	return decoder.Decode(body)
}
