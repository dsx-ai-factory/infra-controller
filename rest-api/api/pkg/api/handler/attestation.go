// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"context"
	"encoding/json"
	"encoding/json/jsontext"
	jsonv2 "encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"mime"
	"net/http"
	"net/url"
	"reflect"
	"sort"
	"strings"
	"unicode/utf8"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	tclient "go.temporal.io/sdk/client"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
)

// The attestation endpoints forward operator text, such as matcher patterns
// and version preconditions, to Core and to the request audit log. Their
// admission is stricter than Echo binding so the strings Core and the audit
// log receive are exactly the ones the operator sent: no repaired UTF-8,
// silently dropped duplicates, or ignored members.

// admitAttestationQuery parses the raw query once and binds it into each of
// dsts when every key and value is valid UTF-8, no key repeats, and every key
// is a query tag of one of dsts. Pass no dsts for a route that accepts no
// query.
func admitAttestationQuery(c echo.Context, dsts ...any) *cutil.APIError {
	values, err := url.ParseQuery(c.Request().URL.RawQuery)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, "Query string is malformed", nil)
	}
	for key, vals := range values {
		if !utf8.ValidString(key) {
			return cutil.NewAPIError(http.StatusBadRequest, "Query parameter names must be valid UTF-8", nil)
		}
		if len(vals) != 1 {
			return cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("Query parameter %s must be specified at most once", key), nil)
		}
		if !utf8.ValidString(vals[0]) {
			return cutil.NewAPIError(http.StatusBadRequest, fmt.Sprintf("Query parameter %s must be valid UTF-8", key), nil)
		}
	}
	err = common.ValidateKnownQueryParams(values, dsts...)
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, err.Error(), nil)
	}
	for _, dst := range dsts {
		err = (&echo.DefaultBinder{}).BindQueryParams(c, dst)
		if err != nil {
			return cutil.NewAPIError(http.StatusBadRequest, "Query parameters have invalid types", nil)
		}
	}
	return nil
}

// attestationPathParam returns one path segment decoded exactly once.
// Echo captures parameters from URL.RawPath when the request used a
// non-canonical escape, so the segment is unescaped here in that case only.
func attestationPathParam(c echo.Context, param, label string) (string, *cutil.APIError) {
	value := c.Param(param)
	if c.Request().URL.RawPath == "" {
		return value, nil
	}
	decoded, err := url.PathUnescape(value)
	if err != nil {
		return "", cutil.NewAPIError(http.StatusBadRequest, label+" path segment is malformed", nil)
	}
	return decoded, nil
}

// attestationMachineID returns the machine ID path segment decoded exactly once.
func attestationMachineID(c echo.Context) (string, *cutil.APIError) {
	return attestationPathParam(c, "id", "machineId")
}

// sendAttestationAdmissionError renders a body admission failure. An Echo
// HTTP error, such as the server's 413 for an oversized body, is returned
// unchanged so Echo renders it; an APIError is sent with its own status.
func sendAttestationAdmissionError(c echo.Context, err error) error {
	var apiErr *cutil.APIError
	if errors.As(err, &apiErr) {
		return apiErr.Send(c)
	}
	return err
}

// requireEmptyAttestationBody reads the whole size-limited body, including for
// chunked requests, and rejects any byte. See sendAttestationAdmissionError
// for the error contract.
func requireEmptyAttestationBody(c echo.Context) error {
	body, err := io.ReadAll(c.Request().Body)
	if err != nil {
		return bodyReadError(err)
	}
	if len(body) > 0 {
		return cutil.NewAPIError(http.StatusBadRequest, "Request body must be empty", nil)
	}
	return nil
}

// errAttestationNullValue marks JSON null where the Go field is not a pointer.
var errAttestationNullValue = errors.New("must not be null")

// rejectNonPointerNull runs before json/v2 decodes each value. json/v2 leaves
// a non-pointer field unchanged on null, which would let null stand in for an
// omitted member, so null is accepted only where the field is a pointer.
var rejectNonPointerNull = jsonv2.UnmarshalFromFunc(func(dec *jsontext.Decoder, v any) error {
	if dec.PeekKind() == 'n' && reflect.TypeOf(v).Elem().Kind() != reflect.Pointer {
		return errAttestationNullValue
	}
	return errors.ErrUnsupported
})

// decodeClosedJSONObject admits one JSON object into dst, which must point to
// a struct. Failures are checked in this order: media type (415), read (the
// server's 413 for an oversized body), then decoding (400). json/v2 rejects
// invalid UTF-8, unpaired surrogate escapes, trailing values, repeated
// members, and members other than dst's exact json names at every level, and
// it decodes strings without repairing them. See
// sendAttestationAdmissionError for the error contract.
func decodeClosedJSONObject(c echo.Context, dst any) error {
	mediaType, _, err := mime.ParseMediaType(c.Request().Header.Get(echo.HeaderContentType))
	if err != nil || mediaType != echo.MIMEApplicationJSON {
		return cutil.NewAPIError(http.StatusUnsupportedMediaType, "Request body must be application/json", nil)
	}
	body, err := io.ReadAll(c.Request().Body)
	if err != nil {
		return bodyReadError(err)
	}
	err = jsonv2.Unmarshal(body, dst, jsonv2.RejectUnknownMembers(true), jsonv2.WithUnmarshalers(rejectNonPointerNull))
	if err != nil {
		return cutil.NewAPIError(http.StatusBadRequest, attestationJSONErrorMessage(err), nil)
	}
	return nil
}

// attestationJSONErrorMessage describes a decoding failure without echoing
// request content. json/v2 error text quotes input bytes, so only the error
// class and a JSON pointer are used. For repeated and unknown members the
// pointer ends with the offending name, so only its parent is reported.
func attestationJSONErrorMessage(err error) string {
	var syntaxErr *jsontext.SyntacticError
	var semanticErr *jsonv2.SemanticError
	switch {
	case errors.As(err, &syntaxErr):
		if errors.Is(err, jsontext.ErrDuplicateName) {
			return errMsgInvalidBodyPrefix + ": repeated member in " + jsonLocation(syntaxErr.JSONPointer.Parent())
		}
		return errMsgInvalidBodyPrefix + ": must be one JSON object of valid UTF-8 text with paired \\u surrogate escapes"
	case errors.As(err, &semanticErr):
		location := jsonLocation(semanticErr.JSONPointer)
		switch {
		case semanticErr.JSONPointer == "":
			return errMsgInvalidBodyPrefix + ": must be a JSON object"
		case errors.Is(err, jsonv2.ErrUnknownName):
			return errMsgInvalidBodyPrefix + ": unknown member in " + jsonLocation(semanticErr.JSONPointer.Parent())
		case errors.Is(err, errAttestationNullValue):
			return errMsgInvalidBodyPrefix + ": " + location + " must not be null"
		}
		return errMsgInvalidBodyPrefix + ": " + location + " has an invalid value"
	}
	return errMsgInvalidBodyPrefix
}

// jsonLocation names a JSON pointer for messages.
func jsonLocation(pointer jsontext.Pointer) string {
	if pointer == "" {
		return "the top-level object"
	}
	return string(pointer)
}

// bodyReadError preserves Echo's body-limit error and reports any other read
// failure as a malformed body.
func bodyReadError(err error) error {
	var httpErr *echo.HTTPError
	if errors.As(err, &httpErr) {
		return httpErr
	}
	return cutil.NewAPIError(http.StatusBadRequest, "Failed to read request body", nil)
}

// Public attestation error messages shared by several endpoints.
const (
	errMsgAttestationProfileNotFound = "No Attestation Profile exists for this hardware class"
	errMsgAttestationJobNotFound     = "Could not find Attestation Job with specified ID"
	errMsgSiteMachineNotFound        = "Site could not find the Machine"
	errMsgSiteRejected               = "Site rejected the request"
	errMsgInvalidBodyPrefix          = "Invalid request body"
)

// Read-back guidance for mutations whose outcome is unknown.
const (
	readBackAttestationProfile = "Read the profile for this Site and hardware class before retrying."
	readBackAttestationJob     = "Read the job and compare each device's cancellationTarget and cancellationRequestedAt with the time this request was sent. Do not retry automatically. A different target recorded at or after that time is a newer competing request: do not resend it. A null target, or a timestamp from before this request, is an earlier record. A manual resend has no precondition and replaces any decision committed after that read, so confirm the required outcome with the job's owner first."
	readBackMachineTrigger     = "Before triggering again, list the Site's attestation jobs once for each status (InProgress, Passed, Failed, Waived), reading every page; keep jobs whose machineIds include this Machine and compare their devices' startedAt with the trigger time. Finding no match does not prove the trigger failed, so do not retry automatically."
)

// attestationOperation describes one attestation endpoint's Core call so its
// failures can be reported without Temporal or backend diagnostics.
type attestationOperation struct {
	// fullMethod is the Core method the endpoint calls
	fullMethod string
	// failure describes the operation for generic failures, such as
	// "Failed to list Attestation Profiles"
	failure string
	// notFound is the 404 message; empty uses failure
	notFound string
	// conflict is the 409 message; empty uses failure
	conflict string
	// unavailable, when set, is the complete 503 message
	unavailable string
	// classifyInternal, when set, maps a Core Internal description that
	// proves nothing was committed to a specific error; nil keeps the 500
	classifyInternal func(desc string) *cutil.APIError
	// readBack, for a mutation, tells the operator how to learn whether a
	// request whose reply was lost was applied. Empty marks a read.
	readBack string
	// accepted is the 202 message of a fire-and-forget action
	accepted string
}

// Core operations behind the attestation endpoints. Keeping them together
// keeps each endpoint's public failure text and recovery guidance reviewable
// in one place.
var (
	opCreateAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_CreateAttestationProfile_FullMethodName,
		failure:    "Failed to create Attestation Profile",
		conflict:   "An Attestation Profile already exists for this hardware class",
		readBack:   readBackAttestationProfile,
	}
	opListAttestationProfiles = attestationOperation{
		fullMethod: corev1.Forge_ListAttestationProfiles_FullMethodName,
		failure:    "Failed to list Attestation Profiles",
	}
	opGetAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_GetAttestationProfile_FullMethodName,
		failure:    "Failed to retrieve Attestation Profile",
		notFound:   errMsgAttestationProfileNotFound,
	}
	opUpdateAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_UpdateAttestationProfile_FullMethodName,
		failure:    "Failed to update Attestation Profile",
		notFound:   errMsgAttestationProfileNotFound,
		readBack:   readBackAttestationProfile,
	}
	opDeleteAttestationProfile = attestationOperation{
		fullMethod: corev1.Forge_DeleteAttestationProfile_FullMethodName,
		failure:    "Failed to delete Attestation Profile",
		notFound:   errMsgAttestationProfileNotFound,
		readBack:   readBackAttestationProfile,
	}
	opGetAttestationCoverage = attestationOperation{
		fullMethod: corev1.Forge_GetAttestationCoverage_FullMethodName,
		failure:    "Failed to retrieve Attestation Coverage",
	}
	opListAttestationJobs = attestationOperation{
		fullMethod: corev1.Forge_ListAttestation_FullMethodName,
		failure:    "Failed to list Attestation Jobs",
	}
	opGetAttestationJob = attestationOperation{
		fullMethod: corev1.Forge_GetAttestation_FullMethodName,
		failure:    "Failed to retrieve Attestation Job",
		notFound:   errMsgAttestationJobNotFound,
	}
	opWaiveAttestationJob = attestationOperation{
		fullMethod: corev1.Forge_WaiveAttestation_FullMethodName,
		failure:    "Failed to waive Attestation Job",
		notFound:   errMsgAttestationJobNotFound,
		readBack:   readBackAttestationJob,
		accepted:   "Attestation Job waive request was accepted",
	}
	opFailAttestationJob = attestationOperation{
		fullMethod: corev1.Forge_FailAttestation_FullMethodName,
		failure:    "Failed to fail Attestation Job",
		notFound:   errMsgAttestationJobNotFound,
		readBack:   readBackAttestationJob,
		accepted:   "Attestation Job fail request was accepted",
	}
	opListMachineAttestationStatuses = attestationOperation{
		fullMethod: corev1.Forge_ListMachineAttestationStatuses_FullMethodName,
		failure:    "Failed to list Machine Attestation statuses",
	}
	opTriggerMachineAttestation = attestationOperation{
		fullMethod:       corev1.Forge_TriggerMachineAttestation_FullMethodName,
		failure:          "Failed to trigger Machine Attestation",
		notFound:         errMsgSiteMachineNotFound,
		unavailable:      "SPDM attestation may be disabled on the Site (Core setting spdm.enabled, false by default), or the Site reply may have been lost. " + readBackMachineTrigger,
		classifyInternal: classifyTriggerInternalError,
		readBack:         readBackMachineTrigger,
	}
	opGetMachineAttestationStatus = attestationOperation{
		fullMethod: corev1.Forge_ListMachineAttestationStatuses_FullMethodName,
		failure:    "Failed to retrieve Machine Attestation status",
		notFound:   errMsgSiteMachineNotFound,
	}
)

// publicError replaces apiErr's message with curated text for its status,
// keeping the status and the original error as a private cause.
func (op attestationOperation) publicError(apiErr *cutil.APIError) *cutil.APIError {
	message := op.failure
	switch apiErr.Code {
	case http.StatusBadRequest:
		message = errMsgSiteRejected
		desc := coreStatusDescription(apiErr.Message)
		if desc != "" {
			message += ": " + desc
		}
	case http.StatusForbidden:
		message = "Site denied the request"
	case http.StatusNotFound:
		if op.notFound != "" {
			message = op.notFound
		}
	case http.StatusConflict:
		if op.conflict != "" {
			message = op.conflict
		}
	case http.StatusPreconditionFailed:
		message = "ifVersionMatch does not match the current version; read the profile again before retrying"
	case http.StatusNotImplemented:
		message = "Site does not support this attestation operation"
	case http.StatusTooManyRequests, http.StatusInternalServerError, http.StatusBadGateway,
		http.StatusServiceUnavailable, http.StatusGatewayTimeout:
		if apiErr.Code == http.StatusInternalServerError && op.classifyInternal != nil {
			classified := op.classifyInternal(coreStatusDescription(apiErr.Message))
			if classified != nil {
				return classified.WithCause(apiErr)
			}
		}
		if apiErr.Code == http.StatusServiceUnavailable && op.unavailable != "" {
			message = op.unavailable
		} else {
			message = op.withReadBack(message)
		}
		out := cutil.NewAPIError(apiErr.Code, message, nil).WithCause(apiErr)
		if op.readBack != "" {
			return out.WithRetryable(false)
		}
		return out
	}
	return cutil.NewAPIError(apiErr.Code, message, nil).WithCause(apiErr)
}

// withReadBack warns, for a mutation, that a failed request may still have
// been applied, and says how to check.
func (op attestationOperation) withReadBack(message string) string {
	if op.readBack == "" {
		return message
	}
	return message + "; the change may have been applied. " + op.readBack
}

// Core Internal descriptions for BMC failures during trigger attester
// discovery. Core discovers attesters before it opens the transaction that
// schedules the job, and the proxy makes a single attempt, so a reply with
// one of these descriptions proves no job was scheduled.
const (
	coreTriggerRedfishTimeoutPrefix = "attestation error: trigger error: failed to advance state: redfish "
	coreTriggerRedfishTimeoutInfix  = " could not finish in "
	coreTriggerRedfishErrorPrefix   = "error in libredfish: "
)

// classifyTriggerInternalError reports a BMC failure during attester
// discovery as 504 or 502 without the read-back warning. It keeps the BMC
// detail private.
func classifyTriggerInternalError(desc string) *cutil.APIError {
	switch {
	case strings.HasPrefix(desc, coreTriggerRedfishTimeoutPrefix) && strings.Contains(desc, coreTriggerRedfishTimeoutInfix):
		return cutil.NewAPIError(http.StatusGatewayTimeout, "Machine BMC did not respond within redfishTimeoutSecs during attester discovery; no attestation job was scheduled", nil)
	case strings.HasPrefix(desc, coreTriggerRedfishErrorPrefix):
		return cutil.NewAPIError(http.StatusBadGateway, "Site failed to query the Machine BMC over Redfish during attester discovery; no attestation job was scheduled", nil)
	default:
		return nil
	}
}

// coreStatusDescription extracts the description from a serialized Core gRPC
// status, dropping the gRPC and Temporal framing around it. It returns "" when
// the message has no description.
func coreStatusDescription(message string) string {
	_, desc, found := strings.Cut(message, "desc = ")
	if !found {
		return ""
	}
	cut := strings.LastIndex(desc, " (type: ")
	if cut >= 0 {
		desc = desc[:cut]
	}
	return strings.TrimSpace(desc)
}

// invalidReplyError logs and reports a Core reply that decoded but broke the
// endpoint's contract. For a mutation it may describe a committed change.
func (op attestationOperation) invalidReplyError(logger zerolog.Logger, cause error) *cutil.APIError {
	logger.Error().Err(cause).Str("method", op.fullMethod).Msg("invalid Core reply")
	return op.publicError(cutil.NewAPIError(http.StatusBadGateway, "", nil).WithCause(cause))
}

// call runs the operation's Core method with strict reply decoding.
func (op attestationOperation) call(ctx context.Context, logger zerolog.Logger, stc tclient.Client, siteID string, req, resp proto.Message) *cutil.APIError {
	apiErr := common.ExecuteCoreGRPCStrictResponse(ctx, stc, op.fullMethod, req, resp, siteID)
	if apiErr != nil {
		logAPIError(logger, apiErr, op.failure)
		return op.publicError(apiErr)
	}
	return nil
}

// authorizeAttestationSite requires a Provider Admin of the org's provider and
// returns the client of the provider's Registered Site.
func authorizeAttestationSite(ctx context.Context, logger zerolog.Logger, dbSession *cdb.Session, scp *sc.ClientPool, org string, user *cdbm.User, siteID string) (tclient.Client, string, *cutil.APIError) {
	return common.AuthorizeProviderSiteForCore(common.AuthorizeProviderSiteForCoreInput{
		Ctx: ctx, Logger: logger, DBSession: dbSession, SCP: scp, Org: org, User: user, SiteID: siteID,
	})
}

// CreateAttestationProfileHandler creates the attestation profile for a
// hardware class.
type CreateAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewCreateAttestationProfileHandler returns an attestation profile creation handler.
func NewCreateAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) CreateAttestationProfileHandler {
	return CreateAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Create Attestation Profile
// @Description Create the SPDM attestation profile for a hardware class recorded on the Site, or the reserved `any` fallback profile.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param request body model.APIAttestationProfileCreateRequest true "Attestation profile"
// @Success 201 {object} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile [post]
func (h CreateAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Create", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiErr := admitAttestationQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var apiReq model.APIAttestationProfileCreateRequest
	err := decodeClosedJSONObject(c, &apiReq)
	if err != nil {
		return sendAttestationAdmissionError(c, err)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile creation request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", siteID).Str("hardwareClass", apiReq.HardwareClass).Str("mode", string(apiReq.Selection.Mode)).Logger()
	logger.Info().Msg("creating attestation profile")

	coreResp := &corev1.AttestationProfile{}
	apiErr = opCreateAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationProfile
	err = resp.FromProtoForClass(apiReq.HardwareClass, coreResp)
	if err != nil {
		return opCreateAttestationProfile.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusCreated, resp)
}

// GetAllAttestationProfileHandler lists a Site's attestation profiles.
type GetAllAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllAttestationProfileHandler returns an attestation profile list handler.
func NewGetAllAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllAttestationProfileHandler {
	return GetAllAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve all Attestation Profiles
// @Description List the Site's SPDM attestation profiles ordered by hardware class.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param pageNumber query integer false "Page number of results returned"
// @Param pageSize query integer false "Number of results per page"
// @Param orderBy query string false "Order by field; only HARDWARE_CLASS_ASC is supported"
// @Success 200 {array} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile [get]
func (h GetAllAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationProfileListRequest
	apiErr := admitAttestationQuery(c, &apiReq.Site, &apiReq.Page)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile list request data", err)
	}
	err = apiReq.ValidatePage()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Failed to validate pagination request data", err)
	}
	page := apiReq.Page

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.Site.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.ListAttestationProfilesResponse{}
	apiErr = opListAttestationProfiles.call(ctx, logger, stc, siteID, &emptypb.Empty{}, coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	profiles := make([]model.APIAttestationProfile, 0, len(coreResp.GetProfiles()))
	for _, p := range coreResp.GetProfiles() {
		var profile model.APIAttestationProfile
		err = profile.FromProto(p)
		if err != nil {
			return opListAttestationProfiles.invalidReplyError(logger, err).Send(c)
		}
		profiles = append(profiles, profile)
	}
	sort.Slice(profiles, func(i, j int) bool { return profiles[i].HardwareClass < profiles[j].HardwareClass })

	total := len(profiles)
	start := min(*page.Offset, total)
	end := min(start+*page.Limit, total)

	pageHeader, err := json.Marshal(pagination.NewPageResponse(*page.PageNumber, *page.PageSize, total, page.OrderByStr))
	if err != nil {
		logger.Error().Err(err).Msg("error marshaling pagination response")
		return cutil.NewAPIErrorResponse(c, http.StatusInternalServerError, "Failed to generate pagination response header", nil)
	}
	c.Response().Header().Set(pagination.ResponseHeaderName, string(pageHeader))
	return c.JSON(http.StatusOK, profiles[start:end])
}

// GetAttestationProfileHandler reads one attestation profile.
type GetAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAttestationProfileHandler returns an attestation profile read handler.
func NewGetAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAttestationProfileHandler {
	return GetAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Attestation Profile
// @Description Read the SPDM attestation profile for a hardware class, including the version to pass as ifVersionMatch when changing it.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param hardwareClass path string true "Hardware class, or any"
// @Param siteId query string true "ID of the Site"
// @Success 200 {object} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile/{hardwareClass} [get]
func (h GetAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationProfileGetRequest
	apiErr := admitAttestationQuery(c, &apiReq)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	apiReq.HardwareClass, apiErr = attestationPathParam(c, "hardwareClass", "hardwareClass")
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.AttestationProfile{}
	apiErr = opGetAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationProfile
	err = resp.FromProtoForClass(apiReq.HardwareClass, coreResp)
	if err != nil {
		return opGetAttestationProfile.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// UpdateAttestationProfileHandler replaces an attestation profile's selection.
type UpdateAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewUpdateAttestationProfileHandler returns an attestation profile update handler.
func NewUpdateAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) UpdateAttestationProfileHandler {
	return UpdateAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Update Attestation Profile
// @Description Replace an attestation profile's selection when ifVersionMatch equals its current version. Setting the any profile to None requires acknowledgeFallbackImpact=true.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param hardwareClass path string true "Hardware class, or any"
// @Param request body model.APIAttestationProfileUpdateRequest true "Attestation profile update"
// @Success 200 {object} model.APIAttestationProfile
// @Router /v2/org/{org}/nico/attestation/profile/{hardwareClass} [patch]
func (h UpdateAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Update", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiErr := admitAttestationQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var apiReq model.APIAttestationProfileUpdateRequest
	err := decodeClosedJSONObject(c, &apiReq)
	if err != nil {
		return sendAttestationAdmissionError(c, err)
	}
	apiReq.HardwareClass, apiErr = attestationPathParam(c, "hardwareClass", "hardwareClass")
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile update request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", siteID).Str("hardwareClass", apiReq.HardwareClass).Str("mode", string(apiReq.Selection.Mode)).Logger()
	logger.Info().Msg("updating attestation profile")

	coreResp := &corev1.AttestationProfile{}
	apiErr = opUpdateAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationProfile
	err = resp.FromProtoForClass(apiReq.HardwareClass, coreResp)
	if err != nil {
		return opUpdateAttestationProfile.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// DeleteAttestationProfileHandler deletes an attestation profile.
type DeleteAttestationProfileHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewDeleteAttestationProfileHandler returns an attestation profile deletion handler.
func NewDeleteAttestationProfileHandler(dbSession *cdb.Session, scp *sc.ClientPool) DeleteAttestationProfileHandler {
	return DeleteAttestationProfileHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Delete Attestation Profile
// @Description Delete an attestation profile when ifVersionMatch equals its current version. Deleting the any profile requires acknowledgeFallbackImpact=true. The request body must be empty.
// @Tags attestation
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param hardwareClass path string true "Hardware class, or any"
// @Param siteId query string true "ID of the Site"
// @Param ifVersionMatch query string true "Version the caller read"
// @Param acknowledgeFallbackImpact query boolean false "Required to delete the any profile"
// @Success 204
// @Router /v2/org/{org}/nico/attestation/profile/{hardwareClass} [delete]
func (h DeleteAttestationProfileHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationProfile", "Delete", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationProfileDeleteRequest
	apiErr := admitAttestationQuery(c, &apiReq)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := requireEmptyAttestationBody(c)
	if err != nil {
		return sendAttestationAdmissionError(c, err)
	}
	apiReq.HardwareClass, apiErr = attestationPathParam(c, "hardwareClass", "hardwareClass")
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Profile deletion request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", siteID).Str("hardwareClass", apiReq.HardwareClass).Logger()
	logger.Info().Msg("deleting attestation profile")

	apiErr = opDeleteAttestationProfile.call(ctx, logger, stc, siteID, apiReq.ToProto(), &corev1.DeleteAttestationProfileResponse{})
	if apiErr != nil {
		return apiErr.Send(c)
	}
	return c.NoContent(http.StatusNoContent)
}

// GetAttestationCoverageHandler reports which profile covers each recorded
// hardware class.
type GetAttestationCoverageHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAttestationCoverageHandler returns an attestation coverage handler.
func NewGetAttestationCoverageHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAttestationCoverageHandler {
	return GetAttestationCoverageHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Attestation Coverage
// @Description Report, for every hardware class recorded on the Site's explored endpoints, which attestation profile would decide attestation and which attester sets the class has reported.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Success 200 {object} model.APIAttestationCoverage
// @Router /v2/org/{org}/nico/attestation/coverage [get]
func (h GetAttestationCoverageHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationCoverage", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var siteQuery model.APIAttestationSiteQuery
	apiErr := admitAttestationQuery(c, &siteQuery)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := siteQuery.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Coverage request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, siteQuery.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.GetAttestationCoverageResponse{}
	apiErr = opGetAttestationCoverage.call(ctx, logger, stc, siteID, &emptypb.Empty{}, coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationCoverage
	err = resp.FromProto(coreResp)
	if err != nil {
		return opGetAttestationCoverage.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetAllAttestationJobHandler lists a Site's retained attestation jobs.
type GetAllAttestationJobHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllAttestationJobHandler returns an attestation job list handler.
func NewGetAllAttestationJobHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllAttestationJobHandler {
	return GetAllAttestationJobHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve all Attestation Jobs
// @Description List one page of the Site's retained attestation jobs with the given aggregate status, ordered by job ID. Pass nextPageToken as pageToken, with the same status, for the next page.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param status query string false "Aggregate status; InProgress when omitted"
// @Param pageSize query integer false "Maximum jobs per page, 1-100"
// @Param pageToken query string false "nextPageToken from the previous page"
// @Param orderBy query string false "Only JOB_ID_ASC is supported"
// @Success 200 {object} model.APIAttestationJobList
// @Router /v2/org/{org}/nico/attestation/job [get]
func (h GetAllAttestationJobHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationJob", "GetAll", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationJobListRequest
	apiErr := admitAttestationQuery(c, &apiReq)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Job list request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.SpdmListAttestationResponse{}
	apiErr = opListAttestationJobs.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationJobList
	err = resp.FromProto(coreResp)
	if err != nil {
		return opListAttestationJobs.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetAttestationJobHandler reads one retained attestation job.
type GetAttestationJobHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAttestationJobHandler returns an attestation job read handler.
func NewGetAttestationJobHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAttestationJobHandler {
	return GetAttestationJobHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Attestation Job
// @Description Read the device rows of one retained attestation job.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param jobId path string true "ID of the attestation job"
// @Param siteId query string true "ID of the Site"
// @Success 200 {object} model.APIAttestationJob
// @Router /v2/org/{org}/nico/attestation/job/{jobId} [get]
func (h GetAttestationJobHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationJob", "Get", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationJobRequest
	apiErr := admitAttestationQuery(c, &apiReq)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	apiReq.JobID, apiErr = attestationPathParam(c, "jobId", "jobId")
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Job request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.SpdmGetAttestationResponse{}
	apiErr = opGetAttestationJob.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationJob
	err = resp.FromProto(apiReq.JobID, coreResp)
	if err != nil {
		return opGetAttestationJob.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// AttestationJobActionHandler waives or fails every retained device of an
// attestation job. Core applies the action to every retained device row of
// the job, across every machine the job covers.
type AttestationJobActionHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewAttestationJobActionHandler returns an attestation job action handler.
func NewAttestationJobActionHandler(dbSession *cdb.Session, scp *sc.ClientPool) AttestationJobActionHandler {
	return AttestationJobActionHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Trigger Attestation Job Action
// @Description Request that every retained device of the job, on every machine it covers, end as Waived (`Waive`) or Failed (`Fail`). Unfinished devices finish after BMC cleanup; completed devices keep their historical phase while the latest request decides the effective result.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param jobId path string true "ID of the attestation job"
// @Param request body model.APIAttestationJobActionRequest true "Site of the job and the action to apply"
// @Success 202 {object} model.APIMessageResponse
// @Router /v2/org/{org}/nico/attestation/job/{jobId}/action [post]
func (h AttestationJobActionHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("AttestationJobAction", "Create", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiErr := admitAttestationQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var apiReq model.APIAttestationJobActionRequest
	err := decodeClosedJSONObject(c, &apiReq)
	if err != nil {
		return sendAttestationAdmissionError(c, err)
	}
	apiReq.JobID, apiErr = attestationPathParam(c, "jobId", "jobId")
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Attestation Job action request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	var op attestationOperation
	switch apiReq.Action {
	case model.AttestationCancellationTargetWaive:
		op = opWaiveAttestationJob
	case model.AttestationCancellationTargetFail:
		op = opFailAttestationJob
	}
	logger = logger.With().Str("siteID", siteID).Str("jobID", apiReq.JobID).Str("action", string(apiReq.Action)).Logger()
	logger.Info().Msg("requesting attestation job action")
	apiErr = op.call(ctx, logger, stc, siteID, apiReq.ToProto(), &emptypb.Empty{})
	if apiErr != nil {
		return apiErr.Send(c)
	}
	return c.JSON(http.StatusAccepted, model.APIMessageResponse{Message: op.accepted})
}

// attestationMachine is an owned machine on a Registered Site.
type attestationMachine struct {
	machine *cdbm.Machine
	stc     tclient.Client
	siteID  string
}

// resolveAttestationMachine requires a Provider Admin whose provider owns the
// machine, which must be present on a Registered Site. A missing or foreign
// machine is 404 so ownership is not disclosed. checkMachine runs before the
// Site client is acquired.
func resolveAttestationMachine(ctx context.Context, logger zerolog.Logger, dbSession *cdb.Session, scp *sc.ClientPool, org string, user *cdbm.User, machineID string, checkMachine func(*cdbm.Machine) *cutil.APIError) (*attestationMachine, *cutil.APIError) {
	if user == nil {
		logger.Error().Msg("invalid User object found in request context")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve current user", nil)
	}
	provider, apiErr := common.IsProvider(ctx, logger, dbSession, org, user, false)
	if apiErr != nil {
		return nil, apiErr
	}
	machine, err := cdbm.NewMachineDAO(dbSession).GetByID(ctx, nil, machineID, []string{cdbm.SiteRelationName}, false)
	if err != nil {
		if errors.Is(err, cdb.ErrDoesNotExist) {
			return nil, cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
		}
		logger.Error().Err(err).Msg("failed to retrieve Machine for attestation")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Machine details, DB error", nil)
	}
	if machine.InfrastructureProviderID != provider.ID {
		return nil, cutil.NewAPIError(http.StatusNotFound, "Could not find Machine with specified ID", nil)
	}
	if machine.Site == nil || machine.Site.ID != machine.SiteID {
		logger.Error().Msg("Machine has no consistent Site relation")
		return nil, cutil.NewAPIError(http.StatusInternalServerError, "Failed to retrieve Site details for Machine, DB error", nil)
	}
	if machine.IsMissingOnSite {
		return nil, cutil.NewAPIError(http.StatusBadRequest, "Machine is missing on Site", nil)
	}
	if checkMachine != nil {
		apiErr = checkMachine(machine)
		if apiErr != nil {
			return nil, apiErr
		}
	}
	stc, apiErr := common.GetRegisteredSiteClient(logger, scp, machine.Site)
	if apiErr != nil {
		return nil, apiErr
	}
	return &attestationMachine{machine: machine, stc: stc, siteID: machine.Site.ID.String()}, nil
}

// TriggerMachineAttestationHandler schedules attestation of a machine's
// devices selected by its profile.
type TriggerMachineAttestationHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewTriggerMachineAttestationHandler returns a machine attestation trigger handler.
func NewTriggerMachineAttestationHandler(dbSession *cdb.Session, scp *sc.ClientPool) TriggerMachineAttestationHandler {
	return TriggerMachineAttestationHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Trigger Machine Attestation
// @Description Schedule SPDM attestation of the devices the machine's attestation profile selects. The receipt reports the job, or why nothing was scheduled. Machines assigned to an Instance are rejected.
// @Tags attestation
// @Accept json
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Param request body model.APIMachineAttestationTriggerRequest true "Trigger options"
// @Success 200 {object} model.APIMachineAttestationTrigger
// @Router /v2/org/{org}/nico/machine/{machineId}/attestation [post]
func (h TriggerMachineAttestationHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "Trigger", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	apiErr := admitAttestationQuery(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	machineID, apiErr := attestationMachineID(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var apiReq model.APIMachineAttestationTriggerRequest
	err := decodeClosedJSONObject(c, &apiReq)
	if err != nil {
		return sendAttestationAdmissionError(c, err)
	}
	apiReq.MachineID = machineID
	err = apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation trigger request data", err)
	}

	target, apiErr := resolveAttestationMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.MachineID, func(m *cdbm.Machine) *cutil.APIError {
		if m.IsAssigned {
			return cutil.NewAPIError(http.StatusBadRequest, "Machine is assigned to an Instance and cannot be attested on demand", nil)
		}
		return nil
	})
	if apiErr != nil {
		return apiErr.Send(c)
	}
	logger = logger.With().Str("siteID", target.siteID).Str("machineID", apiReq.MachineID).Logger()
	logger.Info().Msg("requesting machine attestation")

	coreResp := &corev1.SpdmMachineAttestationTriggerResponse{}
	apiErr = opTriggerMachineAttestation.call(ctx, logger, target.stc, target.siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIMachineAttestationTrigger
	err = resp.FromProto(apiReq.MachineID, coreResp)
	if err != nil {
		return opTriggerMachineAttestation.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetMachineAttestationStatusHandler assesses one machine's attestation live.
type GetMachineAttestationStatusHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetMachineAttestationStatusHandler returns a live machine attestation status handler.
func NewGetMachineAttestationStatusHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetMachineAttestationStatusHandler {
	return GetMachineAttestationStatusHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve Machine Attestation Status
// @Description Assess the machine's attestation using its current profile and BMC component inventory. The assessment is read-only.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param machineId path string true "ID of Machine"
// @Param redfishTimeoutSecs query integer false "Bound on the whole assessment in seconds, 1-35; 30 when omitted"
// @Success 200 {object} model.APIMachineAttestationStatus
// @Router /v2/org/{org}/nico/machine/{machineId}/attestation [get]
func (h GetMachineAttestationStatusHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "GetStatus", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIMachineAttestationStatusRequest
	apiErr := admitAttestationQuery(c, &apiReq)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	apiReq.MachineID, apiErr = attestationMachineID(c)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation status request data", err)
	}

	target, apiErr := resolveAttestationMachine(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.MachineID, nil)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.ListMachineAttestationStatusesResponse{}
	apiErr = opGetMachineAttestationStatus.call(ctx, logger, target.stc, target.siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIMachineAttestationStatus
	err = resp.FromProto(apiReq.MachineID, coreResp)
	if err != nil {
		return opGetMachineAttestationStatus.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}

// GetAllMachineAttestationStatusHandler lists predicted attestation status
// per machine across a Site.
type GetAllMachineAttestationStatusHandler struct {
	dbSession *cdb.Session
	scp       *sc.ClientPool
}

// NewGetAllMachineAttestationStatusHandler returns a fleet attestation status handler.
func NewGetAllMachineAttestationStatusHandler(dbSession *cdb.Session, scp *sc.ClientPool) GetAllMachineAttestationStatusHandler {
	return GetAllMachineAttestationStatusHandler{dbSession: dbSession, scp: scp}
}

// Handle godoc
// @Summary Retrieve all Machine Attestation Statuses
// @Description List one page of per-machine attestation status predicted from each machine's latest retained controller job, ordered by machine ID. Pass nextPageToken as pageToken, with the same filters, for the next page.
// @Tags attestation
// @Produce json
// @Security ApiKeyAuth
// @Param org path string true "Name of NGC organization"
// @Param siteId query string true "ID of the Site"
// @Param status query string false "Keep machines with this status"
// @Param machineType query string false "Host or Dpu"
// @Param pageSize query integer false "Maximum machines per page, 1-100"
// @Param pageToken query string false "nextPageToken from the previous page"
// @Param orderBy query string false "Only MACHINE_ID_ASC is supported"
// @Success 200 {object} model.APIAttestationFleetPage
// @Router /v2/org/{org}/nico/attestation/status [get]
func (h GetAllMachineAttestationStatusHandler) Handle(c echo.Context) error {
	org, dbUser, ctx, logger, handlerSpan := common.SetupHandler("MachineAttestation", "GetAllStatus", c)
	if handlerSpan != nil {
		defer handlerSpan.End()
	}

	var apiReq model.APIAttestationFleetRequest
	apiErr := admitAttestationQuery(c, &apiReq)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	err := apiReq.Validate()
	if err != nil {
		return cutil.NewAPIErrorResponse(c, http.StatusBadRequest, "Error validating Machine Attestation status list request data", err)
	}

	stc, siteID, apiErr := authorizeAttestationSite(ctx, logger, h.dbSession, h.scp, org, dbUser, apiReq.SiteID)
	if apiErr != nil {
		return apiErr.Send(c)
	}

	coreResp := &corev1.ListMachineAttestationStatusesResponse{}
	apiErr = opListMachineAttestationStatuses.call(ctx, logger, stc, siteID, apiReq.ToProto(), coreResp)
	if apiErr != nil {
		return apiErr.Send(c)
	}
	var resp model.APIAttestationFleetPage
	err = resp.FromProto(coreResp)
	if err != nil {
		return opListMachineAttestationStatuses.invalidReplyError(logger, err).Send(c)
	}
	return c.JSON(http.StatusOK, resp)
}
