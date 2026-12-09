// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	tmocks "go.temporal.io/sdk/mocks"
	tp "go.temporal.io/sdk/temporal"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	authz "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/grpcproxy"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	corev1 "github.com/NVIDIA/infra-controller/rest-api/proto/core/gen/v1"
	swe "github.com/NVIDIA/infra-controller/rest-api/site-workflow/pkg/error"
)

// attestationFixture is a Provider Admin with a Registered Site and a
// Temporal client whose proxied Core reply each case configures.
type attestationFixture struct {
	org          string
	siteID       string
	foreignSite  string
	user         *cdbm.User
	provider     *cdbm.InfrastructureProvider
	site         *cdbm.Site
	dbSession    *cdb.Session
	scp          *sc.ClientPool
	proxied      []grpcproxy.Request
	replyJSON    []byte
	replyErr     error
	foreignMachs []string
}

func newAttestationFixture(t *testing.T) *attestationFixture {
	t.Helper()

	dbSession := common.TestInitDB(t)
	t.Cleanup(dbSession.Close)
	common.TestSetupSchema(t, dbSession)

	f := &attestationFixture{org: "test-org", dbSession: dbSession}
	f.user = common.TestBuildUser(t, dbSession, "test-starfleet-id", f.org, []string{authz.ProviderAdminRole})
	f.provider = common.TestBuildInfrastructureProvider(t, dbSession, "Test Provider", f.org, f.user)
	f.site = common.TestBuildSite(t, dbSession, f.provider, "Test Site", f.user)
	_, err := cdbm.NewSiteDAO(dbSession).Update(context.Background(), nil, cdbm.SiteUpdateInput{SiteID: f.site.ID, Status: cutil.GetPtr(cdbm.SiteStatusRegistered)})
	require.NoError(t, err)
	f.site.Status = cdbm.SiteStatusRegistered
	f.siteID = f.site.ID.String()

	otherUser := common.TestBuildUser(t, dbSession, "other-starfleet-id", "other-org", []string{authz.ProviderAdminRole})
	otherProvider := common.TestBuildInfrastructureProvider(t, dbSession, "Other Provider", "other-org", otherUser)
	otherSite := common.TestBuildSite(t, dbSession, otherProvider, "Other Site", otherUser)
	f.foreignSite = otherSite.ID.String()
	f.foreignMachs = []string{common.TestBuildMachine(t, dbSession, otherProvider, otherSite, nil, nil, cdbm.MachineStatusReady).ID}

	wrun := &tmocks.WorkflowRun{}
	wrun.On("Get", mock.Anything, mock.Anything).Run(func(args mock.Arguments) {
		args.Get(1).(*grpcproxy.Response).ResponseJSON = f.replyJSON
	}).Return(func(context.Context, interface{}) error { return f.replyErr })

	tsc := &tmocks.Client{}
	tsc.On("ExecuteWorkflow", mock.Anything, mock.Anything, grpcproxy.Core.WorkflowName, mock.MatchedBy(func(req grpcproxy.Request) bool {
		f.proxied = append(f.proxied, req)
		return true
	})).Return(wrun, nil)

	f.scp = sc.NewClientPool(nil)
	f.scp.IDClientMap[f.siteID] = tsc
	return f
}

// reply sets the next Core reply and clears captured requests.
func (f *attestationFixture) reply(t *testing.T, msg proto.Message, err error) {
	t.Helper()
	f.proxied = nil
	f.replyErr = err
	f.replyJSON = nil
	if msg != nil {
		body, merr := protojson.Marshal(msg)
		require.NoError(t, merr)
		f.replyJSON = body
	}
}

// replyRaw sets the next Core reply to raw JSON.
func (f *attestationFixture) replyRaw(raw string) {
	f.proxied = nil
	f.replyErr = nil
	f.replyJSON = []byte(raw)
}

type attestationRequest struct {
	method      string
	target      string
	contentType string
	body        string
	params      map[string]string
}

func (f *attestationFixture) serve(t *testing.T, handle echo.HandlerFunc, r attestationRequest) *httptest.ResponseRecorder {
	t.Helper()
	var body io.Reader
	if r.body != "" {
		body = strings.NewReader(r.body)
	}
	req := httptest.NewRequest(r.method, r.target, body)
	if r.contentType != "" {
		req.Header.Set(echo.HeaderContentType, r.contentType)
	}
	rec := httptest.NewRecorder()
	ec := echo.New().NewContext(req, rec)
	names := []string{"orgName"}
	values := []string{f.org}
	for k, v := range r.params {
		names = append(names, k)
		values = append(values, v)
	}
	ec.SetParamNames(names...)
	ec.SetParamValues(values...)
	ec.Set("user", f.user)
	err := handle(ec)
	if err != nil {
		ec.Echo().HTTPErrorHandler(err, ec)
	}
	return rec
}

// coreError builds a serialized Core gRPC failure as REST receives it.
func coreError(errType, desc string) error {
	return tp.NewNonRetryableApplicationError("rpc error: code = X desc = "+desc, errType, nil)
}

func testProfileProto(class, version string) *corev1.AttestationProfile {
	return &corev1.AttestationProfile{
		HardwareClass: class,
		Version:       version,
		UpdatedAt:     timestamppb.New(time.Date(2026, 11, 20, 10, 0, 0, 0, time.UTC)),
		UpdatedBy:     "elektra-site-agent",
		Selection:     &corev1.AttesterSelection{Mode: corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALL},
	}
}

// attestationErrorBody is the public shape of an error response.
type attestationErrorBody struct {
	Message   string          `json:"message"`
	Data      json.RawMessage `json:"data"`
	Retryable *bool           `json:"retryable"`
}

func assertAttestationRetryable(t *testing.T, rec *httptest.ResponseRecorder, check bool, want *bool) {
	t.Helper()
	if !check {
		return
	}
	assert.Equal(t, want, decodeAPIError(t, rec).Retryable)
}

func captureAttestationLog(t *testing.T) *bytes.Buffer {
	t.Helper()
	buf := &bytes.Buffer{}
	previous := log.Logger
	log.Logger = zerolog.New(buf)
	t.Cleanup(func() { log.Logger = previous })
	return buf
}

func assertAttestationAttemptLog(t *testing.T, logs *bytes.Buffer, message string, fields ...string) {
	t.Helper()
	if logs == nil {
		return
	}
	text := logs.String()
	assert.Contains(t, text, message)
	for _, field := range fields {
		assert.Contains(t, text, field)
	}
}

func decodeAPIError(t *testing.T, rec *httptest.ResponseRecorder) attestationErrorBody {
	t.Helper()
	var body attestationErrorBody
	require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &body))
	return body
}

func TestCreateAttestationProfileHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewCreateAttestationProfileHandler(f.dbSession, f.scp)
	validBody := `{"siteId":"` + f.siteID + `","hardwareClass":"nvidia_gb200","selection":{"mode":"Allowlist","componentIds":[{"prefix":"VERA_"}]}}`

	cases := []struct {
		name           string
		req            attestationRequest
		replyMsg       proto.Message
		replyRaw       string
		replyErr       error
		wantStatus     int
		wantMessage    string
		wantStarts     int
		checkRetryable bool
		wantRetryable  *bool
	}{
		{name: "creates", req: attestationRequest{body: validBody, contentType: "application/json"}, replyMsg: testProfileProto("nvidia_gb200", "V1-T1"), wantStatus: http.StatusCreated, wantStarts: 1},
		{name: "unsupported media type", req: attestationRequest{body: validBody, contentType: "text/plain"}, wantStatus: http.StatusUnsupportedMediaType},
		{name: "unknown member", req: attestationRequest{body: `{"siteId":"` + f.siteID + `","hardwareClass":"nvidia_gb200","selection":{"mode":"All"},"updatedBy":"me"}`, contentType: "application/json"}, wantStatus: http.StatusBadRequest, wantMessage: "unknown member in the top-level object"},
		{name: "decoded NUL in matcher", req: attestationRequest{body: `{"siteId":"` + f.siteID + `","hardwareClass":"nvidia_gb200","selection":{"mode":"Allowlist","componentIds":[{"exact":"A\u0000"}]}}`, contentType: "application/json"}, wantStatus: http.StatusBadRequest, checkRetryable: true},
		{name: "query string rejected", req: attestationRequest{target: "/?siteId=" + f.siteID, body: validBody, contentType: "application/json"}, wantStatus: http.StatusBadRequest, wantMessage: "unknown query parameter"},
		{name: "foreign site", req: attestationRequest{body: strings.Replace(validBody, f.siteID, f.foreignSite, 1), contentType: "application/json"}, wantStatus: http.StatusForbidden},
		{name: "already exists", req: attestationRequest{body: validBody, contentType: "application/json"}, replyErr: coreError(swe.ErrTypeNICoAlreadyExists, "exists"), wantStatus: http.StatusConflict, wantMessage: "already exists", wantStarts: 1},
		{name: "invalid argument carries Core description", req: attestationRequest{body: validBody, contentType: "application/json"}, replyErr: coreError(swe.ErrTypeNICoInvalidArgument, "hardware class nvidia_gb200 is not recorded"), wantStatus: http.StatusBadRequest, wantMessage: errMsgSiteRejected + ": hardware class nvidia_gb200 is not recorded", wantStarts: 1},
		{name: "unavailable may have committed", req: attestationRequest{body: validBody, contentType: "application/json"}, replyErr: coreError(swe.ErrTypeNICoUnavailable, "conn reset"), wantStatus: http.StatusServiceUnavailable, wantMessage: "may have been applied", wantStarts: 1, checkRetryable: true, wantRetryable: cutil.GetPtr(false)},
		{name: "empty reply cannot confirm", req: attestationRequest{body: validBody, contentType: "application/json"}, replyRaw: `{}`, wantStatus: http.StatusBadGateway, wantMessage: "may have been applied", wantStarts: 1, checkRetryable: true, wantRetryable: cutil.GetPtr(false)},
		{name: "reply for another class", req: attestationRequest{body: validBody, contentType: "application/json"}, replyMsg: testProfileProto("nvidia_gb300", "V1-T1"), wantStatus: http.StatusBadGateway, wantStarts: 1},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.replyRaw != "" {
				f.replyRaw(tc.replyRaw)
			} else {
				f.reply(t, tc.replyMsg, tc.replyErr)
			}
			tc.req.method = http.MethodPost
			if tc.req.target == "" {
				tc.req.target = "/"
			}
			var logs *bytes.Buffer
			if tc.name == "creates" || tc.name == "already exists" {
				logs = captureAttestationLog(t)
			}
			rec := f.serve(t, handler.Handle, tc.req)
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			assertAttestationAttemptLog(t, logs, "creating attestation profile", `"siteID":"`+f.siteID+`"`, `"hardwareClass":"nvidia_gb200"`, `"mode":"Allowlist"`)
			if logs != nil {
				assert.NotContains(t, logs.String(), "VERA_")
			}
			assert.Len(t, f.proxied, tc.wantStarts)
			if tc.wantMessage != "" {
				assert.Contains(t, decodeAPIError(t, rec).Message, tc.wantMessage)
			}
			assertAttestationRetryable(t, rec, tc.checkRetryable, tc.wantRetryable)
			if tc.wantStatus != http.StatusCreated {
				assert.NotContains(t, rec.Body.String(), "rpc error")
				return
			}
			assert.Equal(t, corev1.Forge_CreateAttestationProfile_FullMethodName, f.proxied[0].FullMethod)
			var coreReq corev1.CreateAttestationProfileRequest
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			assert.Equal(t, "nvidia_gb200", coreReq.GetHardwareClass())
			assert.Equal(t, "VERA_", coreReq.GetSelection().GetComponentIds()[0].GetPrefix())
			var resp model.APIAttestationProfile
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			assert.Equal(t, "V1-T1", resp.Version)
		})
	}
}

func TestGetAllAttestationProfileHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewGetAllAttestationProfileHandler(f.dbSession, f.scp)
	listReply := &corev1.ListAttestationProfilesResponse{Profiles: []*corev1.AttestationProfile{
		testProfileProto("nvidia_gb300", "V1"), testProfileProto("any", "V2"), testProfileProto("dell_r760", "V3"),
	}}

	cases := []struct {
		name        string
		query       string
		replyMsg    proto.Message
		wantStatus  int
		wantClasses []string
		wantTotal   int
		wantStarts  int
	}{
		{name: "sorted first page", query: "siteId=" + f.siteID, replyMsg: listReply, wantStatus: http.StatusOK, wantClasses: []string{"any", "dell_r760", "nvidia_gb300"}, wantTotal: 3, wantStarts: 1},
		{name: "second page", query: "siteId=" + f.siteID + "&pageSize=2&pageNumber=2&orderBy=HARDWARE_CLASS_ASC", replyMsg: listReply, wantStatus: http.StatusOK, wantClasses: []string{"nvidia_gb300"}, wantTotal: 3, wantStarts: 1},
		{name: "page past the end", query: "siteId=" + f.siteID + "&pageNumber=5", replyMsg: listReply, wantStatus: http.StatusOK, wantClasses: []string{}, wantTotal: 3, wantStarts: 1},
		{name: "empty list", query: "siteId=" + f.siteID, replyMsg: &corev1.ListAttestationProfilesResponse{}, wantStatus: http.StatusOK, wantClasses: []string{}, wantTotal: 0, wantStarts: 1},
		{name: "descending order unsupported", query: "siteId=" + f.siteID + "&orderBy=HARDWARE_CLASS_DESC", wantStatus: http.StatusBadRequest},
		{name: "zero page number", query: "siteId=" + f.siteID + "&pageNumber=0", wantStatus: http.StatusBadRequest},
		{name: "zero page size", query: "siteId=" + f.siteID + "&pageSize=0", wantStatus: http.StatusBadRequest},
		{name: "repeated site", query: "siteId=" + f.siteID + "&siteId=" + f.siteID, wantStatus: http.StatusBadRequest},
		{name: "missing site", query: "", wantStatus: http.StatusBadRequest},
		{name: "invalid profile in list", query: "siteId=" + f.siteID, replyMsg: &corev1.ListAttestationProfilesResponse{Profiles: []*corev1.AttestationProfile{{HardwareClass: "a_b"}}}, wantStatus: http.StatusBadGateway, wantStarts: 1},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, tc.replyMsg, nil)
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodGet, target: "/?" + tc.query})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			assert.Len(t, f.proxied, tc.wantStarts)
			if tc.wantStatus != http.StatusOK {
				return
			}
			var profiles []model.APIAttestationProfile
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &profiles))
			classes := []string{}
			for _, p := range profiles {
				classes = append(classes, p.HardwareClass)
			}
			assert.Equal(t, tc.wantClasses, classes)
			var page pagination.PageResponse
			require.NoError(t, json.Unmarshal([]byte(rec.Header().Get(pagination.ResponseHeaderName)), &page))
			assert.Equal(t, tc.wantTotal, page.Total)
			assert.Equal(t, model.AttestationProfileOrderByHardwareClassAsc, *page.OrderBy)
		})
	}
}

func TestGetAttestationProfileHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewGetAttestationProfileHandler(f.dbSession, f.scp)
	profileJSON, err := protojson.Marshal(testProfileProto("nvidia_gb200", "V1-T1"))
	require.NoError(t, err)
	require.Greater(t, len(profileJSON), 1)
	require.Equal(t, byte('}'), profileJSON[len(profileJSON)-1])
	futureJSON := string(profileJSON[:len(profileJSON)-1]) + `,"futureField":true}`

	cases := []struct {
		name           string
		class          string
		query          string
		replyMsg       proto.Message
		replyRaw       string
		replyErr       error
		wantStatus     int
		wantMessage    string
		checkRetryable bool
		wantRetryable  *bool
	}{
		{name: "reads", class: "nvidia_gb200", query: "siteId=" + f.siteID, replyMsg: testProfileProto("nvidia_gb200", "V1-T1"), wantStatus: http.StatusOK},
		{name: "representable reply", class: "nvidia_gb200", query: "siteId=" + f.siteID, replyRaw: string(profileJSON), wantStatus: http.StatusOK},
		{name: "not found", class: "nvidia_gb200", query: "siteId=" + f.siteID, replyErr: coreError(swe.ErrTypeNICoObjectNotFound, "missing"), wantStatus: http.StatusNotFound, wantMessage: "No Attestation Profile"},
		{name: "invalid class", class: "Nvidia", query: "siteId=" + f.siteID, wantStatus: http.StatusBadRequest},
		{name: "unknown query", class: "nvidia_gb200", query: "siteId=" + f.siteID + "&x=1", wantStatus: http.StatusBadRequest},
		{name: "newer Site field", class: "nvidia_gb200", query: "siteId=" + f.siteID, replyRaw: futureJSON, wantStatus: http.StatusBadGateway, checkRetryable: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.replyRaw != "" {
				f.replyRaw(tc.replyRaw)
			} else {
				f.reply(t, tc.replyMsg, tc.replyErr)
			}
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodGet, target: "/?" + tc.query, params: map[string]string{"hardwareClass": tc.class}})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			if tc.wantMessage != "" {
				assert.Contains(t, decodeAPIError(t, rec).Message, tc.wantMessage)
			}
			assertAttestationRetryable(t, rec, tc.checkRetryable, tc.wantRetryable)
			if tc.wantStatus == http.StatusOK {
				var coreReq corev1.GetAttestationProfileRequest
				require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
				assert.Equal(t, tc.class, coreReq.GetHardwareClass())
			}
		})
	}
}

func TestUpdateAttestationProfileHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewUpdateAttestationProfileHandler(f.dbSession, f.scp)
	body := func(version string) string {
		return `{"siteId":"` + f.siteID + `","selection":{"mode":"None"},"ifVersionMatch":` + version + `}`
	}

	cases := []struct {
		name        string
		class       string
		body        string
		replyMsg    proto.Message
		replyErr    error
		wantStatus  int
		wantMessage string
		wantStarts  int
		wantVersion string
	}{
		{name: "forwards version verbatim", class: "nvidia_gb200", body: body(`" V1-T1 "`), replyMsg: testProfileProto("nvidia_gb200", "V2-T2"), wantStatus: http.StatusOK, wantStarts: 1, wantVersion: " V1-T1 "},
		{name: "literal backslash u0000 reaches Core", class: "nvidia_gb200", body: body(`"\\u0000"`), replyErr: coreError(swe.ErrTypeNICoInvalidArgument, "invalid version"), wantStatus: http.StatusBadRequest, wantStarts: 1, wantVersion: `\u0000`},
		{name: "decoded NUL rejected locally", class: "nvidia_gb200", body: body(`"V1\u0000"`), wantStatus: http.StatusBadRequest, wantMessage: "Error validating"},
		{name: "missing version", class: "nvidia_gb200", body: `{"siteId":"` + f.siteID + `","selection":{"mode":"All"}}`, wantStatus: http.StatusBadRequest},
		{name: "any to None needs acknowledgement", class: "any", body: body(`"V1"`), wantStatus: http.StatusBadRequest},
		{name: "any to None acknowledged", class: "any", body: `{"siteId":"` + f.siteID + `","selection":{"mode":"None"},"ifVersionMatch":"V1","acknowledgeFallbackImpact":true}`, replyMsg: testProfileProto("any", "V2"), wantStatus: http.StatusOK, wantStarts: 1, wantVersion: "V1"},
		{name: "stale version", class: "nvidia_gb200", body: body(`"V1"`), replyErr: coreError(swe.ErrTypeNICoFailedPrecondition, "stale"), wantStatus: http.StatusPreconditionFailed, wantMessage: "read the profile again", wantStarts: 1, wantVersion: "V1"},
		{name: "class in body is not a member", class: "nvidia_gb200", body: `{"siteId":"` + f.siteID + `","hardwareClass":"x_y","selection":{"mode":"All"},"ifVersionMatch":"V1"}`, wantStatus: http.StatusBadRequest},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, tc.replyMsg, tc.replyErr)
			var logs *bytes.Buffer
			if tc.name == "forwards version verbatim" {
				logs = captureAttestationLog(t)
			}
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodPatch, target: "/", contentType: "application/json", body: tc.body, params: map[string]string{"hardwareClass": tc.class}})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			assertAttestationAttemptLog(t, logs, "updating attestation profile", `"siteID":"`+f.siteID+`"`, `"hardwareClass":"nvidia_gb200"`, `"mode":"None"`)
			require.Len(t, f.proxied, tc.wantStarts)
			if tc.wantMessage != "" {
				assert.Contains(t, decodeAPIError(t, rec).Message, tc.wantMessage)
			}
			if tc.wantStarts == 0 {
				return
			}
			var coreReq corev1.UpdateAttestationProfileRequest
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			assert.Equal(t, tc.class, coreReq.GetHardwareClass())
			assert.Equal(t, tc.wantVersion, coreReq.GetIfVersionMatch())
		})
	}
}

func TestDeleteAttestationProfileHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewDeleteAttestationProfileHandler(f.dbSession, f.scp)

	cases := []struct {
		name       string
		class      string
		query      string
		body       string
		replyErr   error
		wantStatus int
		wantStarts int
	}{
		{name: "deletes", class: "nvidia_gb200", query: "siteId=" + f.siteID + "&ifVersionMatch=V1", wantStatus: http.StatusNoContent, wantStarts: 1},
		{name: "nonempty body", class: "nvidia_gb200", query: "siteId=" + f.siteID + "&ifVersionMatch=V1", body: "{}", wantStatus: http.StatusBadRequest},
		{name: "invalid UTF-8 version", class: "nvidia_gb200", query: "siteId=" + f.siteID + "&ifVersionMatch=%FF", wantStatus: http.StatusBadRequest},
		{name: "decoded NUL version", class: "nvidia_gb200", query: "siteId=" + f.siteID + "&ifVersionMatch=%00", wantStatus: http.StatusBadRequest},
		{name: "any without acknowledgement", class: "any", query: "siteId=" + f.siteID + "&ifVersionMatch=V1", wantStatus: http.StatusBadRequest},
		{name: "any acknowledged", class: "any", query: "siteId=" + f.siteID + "&ifVersionMatch=V1&acknowledgeFallbackImpact=true", wantStatus: http.StatusNoContent, wantStarts: 1},
		{name: "absent profile", class: "nvidia_gb200", query: "siteId=" + f.siteID + "&ifVersionMatch=V1", replyErr: coreError(swe.ErrTypeNICoObjectNotFound, "gone"), wantStatus: http.StatusNotFound, wantStarts: 1},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, nil, tc.replyErr)
			if tc.replyErr == nil {
				f.replyRaw(`{}`)
			}
			var logs *bytes.Buffer
			if tc.name == "deletes" {
				logs = captureAttestationLog(t)
			}
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodDelete, target: "/?" + tc.query, body: tc.body, params: map[string]string{"hardwareClass": tc.class}})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			assertAttestationAttemptLog(t, logs, "deleting attestation profile", `"siteID":"`+f.siteID+`"`, `"hardwareClass":"nvidia_gb200"`)
			if logs != nil {
				assert.NotContains(t, logs.String(), `"mode"`)
			}
			assert.Len(t, f.proxied, tc.wantStarts)
			if tc.wantStatus == http.StatusNoContent {
				assert.Empty(t, rec.Body.String())
				var coreReq corev1.DeleteAttestationProfileRequest
				require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
				assert.Equal(t, "V1", coreReq.GetIfVersionMatch())
			}
		})
	}
}

func TestGetAttestationCoverageHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewGetAttestationCoverageHandler(f.dbSession, f.scp)
	all := corev1.AttesterSelectionMode_ATTESTER_SELECTION_MODE_ALL

	cases := []struct {
		name       string
		query      string
		replyMsg   proto.Message
		wantStatus int
		wantJSON   string
	}{
		{name: "report", query: "siteId=" + f.siteID, replyMsg: &corev1.GetAttestationCoverageResponse{AnyProfileMode: &all, Entries: []*corev1.AttestationCoverageEntry{
			{HardwareClass: "", ExploredEndpoints: 2, Coverage: corev1.AttestationCoverage_ATTESTATION_COVERAGE_ANY_FALLBACK, Mode: &all},
		}}, wantStatus: http.StatusOK, wantJSON: `{"anyProfileMode":"All","entries":[{"hardwareClass":"","exploredEndpoints":2,"coverage":"AnyFallback","mode":"All","attesterSets":[]}]}`},
		{name: "missing site", query: "", wantStatus: http.StatusBadRequest},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, tc.replyMsg, nil)
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodGet, target: "/?" + tc.query})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			if tc.wantJSON != "" {
				assert.JSONEq(t, tc.wantJSON, rec.Body.String())
				assert.Equal(t, corev1.Forge_GetAttestationCoverage_FullMethodName, f.proxied[0].FullMethod)
			}
		})
	}
}

// buildAttestationMachine creates a machine owned by the fixture's provider.
func (f *attestationFixture) buildAttestationMachine(t *testing.T, update cdbm.MachineUpdateInput) string {
	t.Helper()
	m := common.TestBuildMachine(t, f.dbSession, f.provider, f.site, nil, nil, cdbm.MachineStatusReady)
	update.MachineID = m.ID
	_, err := cdbm.NewMachineDAO(f.dbSession).Update(context.Background(), nil, update)
	require.NoError(t, err)
	return m.ID
}

// serveRouted serves the request through a real Echo router so path
// parameters are captured as in production.
func (f *attestationFixture) serveRouted(t *testing.T, method, route, target, contentType, body string, handle echo.HandlerFunc) *httptest.ResponseRecorder {
	t.Helper()
	e := echo.New()
	e.Add(method, "/org/:orgName"+route, func(c echo.Context) error {
		c.Set("user", f.user)
		return handle(c)
	})
	var req *http.Request
	if body == "" {
		req = httptest.NewRequest(method, "/org/"+f.org+target, nil)
	} else {
		req = httptest.NewRequest(method, "/org/"+f.org+target, strings.NewReader(body))
	}
	if contentType != "" {
		req.Header.Set(echo.HeaderContentType, contentType)
	}
	rec := httptest.NewRecorder()
	e.ServeHTTP(rec, req)
	return rec
}

func TestTriggerMachineAttestationHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewTriggerMachineAttestationHandler(f.dbSession, f.scp)
	ready := f.buildAttestationMachine(t, cdbm.MachineUpdateInput{})
	assigned := f.buildAttestationMachine(t, cdbm.MachineUpdateInput{IsAssigned: cutil.GetPtr(true)})
	missing := f.buildAttestationMachine(t, cdbm.MachineUpdateInput{IsMissingOnSite: cutil.GetPtr(true)})
	jobID := "4f0c6f0e-7f1d-4a43-9a52-6a1f6f4c0b11"
	receipt := func(machineID string) *corev1.SpdmMachineAttestationTriggerResponse {
		return &corev1.SpdmMachineAttestationTriggerResponse{
			MachineId:               &corev1.MachineId{Id: machineID},
			DevicesUnderAttestation: 1,
			Outcome:                 corev1.SpdmSchedulingOutcome_SPDM_SCHEDULING_OUTCOME_SCHEDULED,
			ProfileVersion:          cutil.GetPtr("V1"),
			StartedAt:               timestamppb.New(time.Date(2026, 11, 20, 10, 0, 0, 0, time.UTC)),
			JobId:                   &corev1.UUID{Value: jobID},
			AttesterIds:             []string{"VERA_CPU_0"},
		}
	}
	const body = `{"redfishTimeoutSecs":5}`

	cases := []struct {
		name           string
		target         string
		body           string
		replyMsg       proto.Message
		replyErr       error
		wantStatus     int
		wantMessage    string
		wantStarts     int
		checkRetryable bool
		wantRetryable  *bool
	}{
		{name: "schedules", target: "/machine/" + ready + "/attestation", body: body, replyMsg: receipt(ready), wantStatus: http.StatusOK, wantStarts: 1},
		{name: "assigned machine", target: "/machine/" + assigned + "/attestation", body: body, wantStatus: http.StatusBadRequest, wantMessage: "assigned"},
		{name: "missing on site", target: "/machine/" + missing + "/attestation", body: body, wantStatus: http.StatusBadRequest},
		{name: "unknown machine", target: "/machine/no-such-machine/attestation", body: body, wantStatus: http.StatusNotFound},
		{name: "foreign machine is not disclosed", target: "/machine/" + f.foreignMachs[0] + "/attestation", body: body, wantStatus: http.StatusNotFound},
		{name: "control character in path", target: "/machine/a%09b/attestation", body: body, wantStatus: http.StatusBadRequest, wantMessage: "Error validating"},
		{name: "non-ASCII in path", target: "/machine/%C3%A9/attestation", body: body, wantStatus: http.StatusBadRequest},
		{name: "timeout above cap", target: "/machine/" + ready + "/attestation", body: `{"redfishTimeoutSecs":11}`, wantStatus: http.StatusBadRequest, checkRetryable: true},
		{name: "attester override is not accepted", target: "/machine/" + ready + "/attestation", body: `{"redfishTimeoutSecs":5,"attesterIdRegex":null}`, wantStatus: http.StatusBadRequest, wantMessage: "unknown member"},
		{name: "disabled or lost reply", target: "/machine/" + ready + "/attestation", body: body, replyErr: coreError(swe.ErrTypeNICoUnavailable, "spdm disabled"), wantStatus: http.StatusServiceUnavailable, wantMessage: "Core setting spdm.enabled, false by default", wantStarts: 1, checkRetryable: true, wantRetryable: cutil.GetPtr(false)},
		// Descriptions copied from Core's trigger path, so a Core wording
		// change fails here rather than silently restoring the 500.
		{name: "BMC client creation timeout", target: "/machine/" + ready + "/attestation", body: body, replyErr: coreError("NICoInternal", "attestation error: trigger error: failed to advance state: redfish creation could not finish in 5 seconds"), wantStatus: http.StatusGatewayTimeout, wantMessage: "no attestation job was scheduled", wantStarts: 1, checkRetryable: true},
		{name: "BMC service root timeout", target: "/machine/" + ready + "/attestation", body: body, replyErr: coreError("NICoInternal", "attestation error: trigger error: failed to advance state: redfish service_root could not finish in 5 seconds"), wantStatus: http.StatusGatewayTimeout, wantMessage: "no attestation job was scheduled", wantStarts: 1, checkRetryable: true},
		{name: "BMC component integrity timeout", target: "/machine/" + ready + "/attestation", body: body, replyErr: coreError("NICoInternal", "attestation error: trigger error: failed to advance state: redfish get_component_integrities could not finish in 5 seconds"), wantStatus: http.StatusGatewayTimeout, wantMessage: "no attestation job was scheduled", wantStarts: 1, checkRetryable: true},
		{name: "BMC Redfish failure hides detail", target: "/machine/" + ready + "/attestation", body: body, replyErr: coreError("NICoInternal", "error in libredfish: Failed Redfish operation: get service root. Details: 10.0.0.9 refused."), wantStatus: http.StatusBadGateway, wantMessage: "no attestation job was scheduled", wantStarts: 1, checkRetryable: true},
		{name: "other internal error may have committed", target: "/machine/" + ready + "/attestation", body: body, replyErr: coreError("NICoInternal", "attestation error: trigger error: unable to perform database transaction: reset"), wantStatus: http.StatusInternalServerError, wantMessage: "Finding no match does not prove the trigger failed", wantStarts: 1, checkRetryable: true, wantRetryable: cutil.GetPtr(false)},
		{name: "receipt for another machine", target: "/machine/" + ready + "/attestation", body: body, replyMsg: receipt("other"), wantStatus: http.StatusBadGateway, wantMessage: "Finding no match does not prove the trigger failed", wantStarts: 1, checkRetryable: true, wantRetryable: cutil.GetPtr(false)},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, tc.replyMsg, tc.replyErr)
			var logs *bytes.Buffer
			if tc.name == "schedules" {
				logs = captureAttestationLog(t)
			}
			rec := f.serveRouted(t, http.MethodPost, "/machine/:id/attestation", tc.target, "application/json", tc.body, handler.Handle)
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			assertAttestationAttemptLog(t, logs, "requesting machine attestation", `"siteID":"`+f.siteID+`"`, `"machineID":"`+ready+`"`)
			assert.NotContains(t, rec.Body.String(), "10.0.0.9")
			if logs != nil {
				assert.NotContains(t, logs.String(), "VERA_")
			}
			require.Len(t, f.proxied, tc.wantStarts)
			if tc.wantMessage != "" {
				assert.Contains(t, decodeAPIError(t, rec).Message, tc.wantMessage)
			}
			assertAttestationRetryable(t, rec, tc.checkRetryable, tc.wantRetryable)
			if tc.wantStatus != http.StatusOK {
				return
			}
			var coreReq corev1.SpdmMachineAttestationTriggerRequest
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			assert.Equal(t, ready, coreReq.GetMachineId().GetId())
			assert.Equal(t, uint32(5), coreReq.GetRedfishTimeoutSecs())
			assert.Nil(t, coreReq.AttesterIdRegex)
			var resp model.APIMachineAttestationTrigger
			require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
			assert.Equal(t, jobID, *resp.JobID)
		})
	}
}

func TestGetMachineAttestationStatusHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewGetMachineAttestationStatusHandler(f.dbSession, f.scp)
	assigned := f.buildAttestationMachine(t, cdbm.MachineUpdateInput{IsAssigned: cutil.GetPtr(true)})
	selected := corev1.SpdmAttesterSelectionStatus_SPDM_ATTESTER_SELECTION_STATUS_SELECTED
	failed := corev1.SpdmAttestationStatus_SPDM_ATT_FAILED
	status := &corev1.ListMachineAttestationStatusesResponse{Statuses: []*corev1.SpdmMachineAttestationStatus{
		{MachineId: &corev1.MachineId{Id: assigned}, AttestationStatus: &failed, AttesterSelectionStatus: &selected},
	}}

	cases := []struct {
		name        string
		target      string
		replyMsg    proto.Message
		replyErr    error
		wantStatus  int
		wantTimeout *uint32
		wantStarts  int
	}{
		{name: "assigned machines can be read", target: "/machine/" + assigned + "/attestation", replyMsg: status, wantStatus: http.StatusOK, wantStarts: 1},
		{name: "explicit timeout", target: "/machine/" + assigned + "/attestation?redfishTimeoutSecs=35", replyMsg: status, wantStatus: http.StatusOK, wantTimeout: cutil.GetPtr(uint32(35)), wantStarts: 1},
		{name: "timeout above cap", target: "/machine/" + assigned + "/attestation?redfishTimeoutSecs=36", wantStatus: http.StatusBadRequest},
		{name: "non-numeric timeout", target: "/machine/" + assigned + "/attestation?redfishTimeoutSecs=x", wantStatus: http.StatusBadRequest},
		{name: "deadline exceeded", target: "/machine/" + assigned + "/attestation", replyErr: coreError(swe.ErrTypeNICoDeadlineExceeded, "slow BMC"), wantStatus: http.StatusGatewayTimeout, wantStarts: 1},
		{name: "fleet-shaped reply", target: "/machine/" + assigned + "/attestation", replyMsg: &corev1.ListMachineAttestationStatusesResponse{}, wantStatus: http.StatusBadGateway, wantStarts: 1},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, tc.replyMsg, tc.replyErr)
			rec := f.serveRouted(t, http.MethodGet, "/machine/:id/attestation", tc.target, "", "", handler.Handle)
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			require.Len(t, f.proxied, tc.wantStarts)
			if tc.wantStatus != http.StatusOK {
				return
			}
			var coreReq corev1.ListMachineAttestationStatusesRequest
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			assert.Equal(t, assigned, coreReq.GetMachine().GetMachineId().GetId())
			assert.Equal(t, tc.wantTimeout, coreReq.GetMachine().RedfishTimeoutSecs)
			assert.JSONEq(t, `{"machineId":"`+assigned+`","attestationStatus":"Failed","attesterSelectionStatus":"Selected"}`, rec.Body.String())
		})
	}
}

// tooLargeReader fails like Echo's body-limit reader.
type tooLargeReader struct{}

func (tooLargeReader) Read([]byte) (int, error) { return 0, echo.ErrStatusRequestEntityTooLarge }

func newAdmissionContext(method, target, contentType string, body io.Reader) echo.Context {
	req := httptest.NewRequest(method, target, body)
	if contentType != "" {
		req.Header.Set(echo.HeaderContentType, contentType)
	}
	return echo.New().NewContext(req, httptest.NewRecorder())
}

// admissionStatus returns the status an admission error renders as.
func admissionStatus(t *testing.T, err error) int {
	t.Helper()
	var apiErr *cutil.APIError
	if errors.As(err, &apiErr) {
		return apiErr.Code
	}
	var httpErr *echo.HTTPError
	require.ErrorAs(t, err, &httpErr)
	return httpErr.Code
}

func TestAdmitAttestationQuery(t *testing.T) {
	var deleteReq model.APIAttestationProfileDeleteRequest
	cases := []struct {
		name     string
		rawQuery string
		dtos     []any
		wantErr  string
	}{
		{name: "known keys", rawQuery: "siteId=a&ifVersionMatch=V1", dtos: []any{&deleteReq}},
		{name: "no query on bodyless route", rawQuery: "", dtos: nil},
		{name: "unknown key", rawQuery: "siteId=a&force=true", dtos: []any{&deleteReq}, wantErr: "unknown query parameter"},
		{name: "query on route without query", rawQuery: "siteId=a", dtos: nil, wantErr: "unknown query parameter"},
		{name: "repeated identical key", rawQuery: "siteId=a&siteId=a", dtos: []any{&deleteReq}, wantErr: "at most once"},
		{name: "percent-encoded alias repeats key", rawQuery: "siteId=a&%73iteId=b", dtos: []any{&deleteReq}, wantErr: "at most once"},
		{name: "invalid UTF-8 value", rawQuery: "ifVersionMatch=%FF", dtos: []any{&deleteReq}, wantErr: "valid UTF-8"},
		{name: "invalid UTF-8 key", rawQuery: "%FF=1", dtos: []any{&deleteReq}, wantErr: "valid UTF-8"},
		{name: "malformed escape", rawQuery: "siteId=%zz", dtos: []any{&deleteReq}, wantErr: "malformed"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c := newAdmissionContext(http.MethodGet, "/?"+tc.rawQuery, "", nil)
			apiErr := admitAttestationQuery(c, tc.dtos...)
			if tc.wantErr == "" {
				require.Nil(t, apiErr)
				return
			}
			require.NotNil(t, apiErr)
			assert.Equal(t, http.StatusBadRequest, apiErr.Code)
			assert.Contains(t, apiErr.Message, tc.wantErr)
		})
	}
}

func TestDecodeClosedJSONObject(t *testing.T) {
	cases := []struct {
		name        string
		contentType string
		body        io.Reader
		wantStatus  int
		wantMessage string
		check       func(*testing.T, model.APIAttestationProfileUpdateRequest)
	}{
		{
			name:        "accepts exact members",
			contentType: "application/json; charset=utf-8",
			body:        strings.NewReader(`{"siteId":"s","selection":{"mode":"Allowlist","componentIds":[{"exact":"A","prefix":null}]},"ifVersionMatch":"V1"}`),
			check: func(t *testing.T, r model.APIAttestationProfileUpdateRequest) {
				require.NotNil(t, r.Selection)
				assert.Equal(t, "A", *r.Selection.ComponentIDs[0].Exact)
				assert.False(t, r.AcknowledgeFallbackImpact)
			},
		},
		{
			name:        "preserves escaped replacement character and literal backslash u",
			contentType: "application/json",
			body:        strings.NewReader(`{"ifVersionMatch":"�\\u0000😀"}`),
			check: func(t *testing.T, r model.APIAttestationProfileUpdateRequest) {
				assert.Equal(t, "�\\u0000\U0001F600", *r.IfVersionMatch)
			},
		},
		{name: "missing media type", body: strings.NewReader(`{}`), wantStatus: http.StatusUnsupportedMediaType},
		{name: "wrong media type", contentType: "text/plain", body: strings.NewReader(`{}`), wantStatus: http.StatusUnsupportedMediaType},
		{name: "oversized body keeps 413", contentType: "application/json", body: tooLargeReader{}, wantStatus: http.StatusRequestEntityTooLarge},
		{name: "invalid UTF-8", contentType: "application/json", body: strings.NewReader("{\"ifVersionMatch\":\"\xff\"}"), wantStatus: http.StatusBadRequest, wantMessage: "UTF-8"},
		{name: "unpaired high surrogate", contentType: "application/json", body: strings.NewReader(`{"ifVersionMatch":"\uD800x"}`), wantStatus: http.StatusBadRequest, wantMessage: "surrogate"},
		{name: "lone low surrogate", contentType: "application/json", body: strings.NewReader(`{"ifVersionMatch":"\uDC00"}`), wantStatus: http.StatusBadRequest, wantMessage: "surrogate"},
		{name: "surrogate in member name", contentType: "application/json", body: strings.NewReader(`{"\uD800":1}`), wantStatus: http.StatusBadRequest, wantMessage: "surrogate"},
		{name: "malformed JSON", contentType: "application/json", body: strings.NewReader(`{"siteId":`), wantStatus: http.StatusBadRequest, wantMessage: "one JSON object"},
		{name: "top-level array", contentType: "application/json", body: strings.NewReader(`[]`), wantStatus: http.StatusBadRequest, wantMessage: "must be a JSON object"},
		{name: "top-level null", contentType: "application/json", body: strings.NewReader(`null`), wantStatus: http.StatusBadRequest, wantMessage: "must be a JSON object"},
		{name: "empty body", contentType: "application/json", body: strings.NewReader(``), wantStatus: http.StatusBadRequest, wantMessage: "one JSON object"},
		{name: "trailing value", contentType: "application/json", body: strings.NewReader(`{} {}`), wantStatus: http.StatusBadRequest},
		{name: "unknown member", contentType: "application/json", body: strings.NewReader(`{"hardwareClass":"a_b"}`), wantStatus: http.StatusBadRequest, wantMessage: "unknown member in the top-level object"},
		{name: "case-folded member", contentType: "application/json", body: strings.NewReader(`{"SiteId":"s"}`), wantStatus: http.StatusBadRequest, wantMessage: "unknown member in the top-level object"},
		{name: "repeated member", contentType: "application/json", body: strings.NewReader(`{"siteId":"a","siteId":"b"}`), wantStatus: http.StatusBadRequest, wantMessage: "repeated"},
		{name: "repeated member spelled with escape", contentType: "application/json", body: strings.NewReader(`{"siteId":"a","site\u0049d":"b"}`), wantStatus: http.StatusBadRequest, wantMessage: "repeated"},
		{name: "unknown nested member", contentType: "application/json", body: strings.NewReader(`{"selection":{"mode":"All","regex":null}}`), wantStatus: http.StatusBadRequest, wantMessage: "unknown member in /selection"},
		{name: "repeated nested member", contentType: "application/json", body: strings.NewReader(`{"selection":{"mode":"All","mode":"None"}}`), wantStatus: http.StatusBadRequest, wantMessage: "repeated member in /selection"},
		{name: "null for non-nullable member", contentType: "application/json", body: strings.NewReader(`{"acknowledgeFallbackImpact":null}`), wantStatus: http.StatusBadRequest, wantMessage: "/acknowledgeFallbackImpact must not be null"},
		{name: "null list element", contentType: "application/json", body: strings.NewReader(`{"selection":{"mode":"Allowlist","componentIds":[null]}}`), wantStatus: http.StatusBadRequest, wantMessage: "/selection/componentIds/0 must not be null"},
		{name: "null for nullable members", contentType: "application/json", body: strings.NewReader(`{"selection":null,"ifVersionMatch":null}`),
			check: func(t *testing.T, r model.APIAttestationProfileUpdateRequest) {
				assert.Nil(t, r.Selection)
				assert.Nil(t, r.IfVersionMatch)
			}},
		{name: "wrong scalar type", contentType: "application/json", body: strings.NewReader(`{"siteId":1}`), wantStatus: http.StatusBadRequest, wantMessage: "/siteId has an invalid value"},
		{name: "path field is not a member", contentType: "application/json", body: strings.NewReader(`{"HardwareClass":"a_b"}`), wantStatus: http.StatusBadRequest, wantMessage: "unknown member"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c := newAdmissionContext(http.MethodPatch, "/", tc.contentType, tc.body)
			var dst model.APIAttestationProfileUpdateRequest
			err := decodeClosedJSONObject(c, &dst)
			if tc.wantStatus == 0 {
				require.NoError(t, err)
				tc.check(t, dst)
				return
			}
			require.Error(t, err)
			assert.Equal(t, tc.wantStatus, admissionStatus(t, err))
			if tc.wantMessage != "" {
				assert.Contains(t, err.Error(), tc.wantMessage)
			}
			for _, echoed := range []string{"\\uD800", "\\uDC00", "SiteId", "hardwareClass", "regex", "None\""} {
				assert.NotContains(t, err.Error(), echoed, "error must not echo request content")
			}
		})
	}
}

func TestRequireEmptyAttestationBody(t *testing.T) {
	cases := []struct {
		name       string
		body       io.Reader
		wantStatus int
	}{
		{name: "no body", body: nil},
		{name: "whitespace", body: strings.NewReader(" "), wantStatus: http.StatusBadRequest},
		{name: "empty object", body: strings.NewReader("{}"), wantStatus: http.StatusBadRequest},
		{name: "oversized", body: tooLargeReader{}, wantStatus: http.StatusRequestEntityTooLarge},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c := newAdmissionContext(http.MethodDelete, "/", "", tc.body)
			err := requireEmptyAttestationBody(c)
			if tc.wantStatus == 0 {
				require.NoError(t, err)
				return
			}
			assert.Equal(t, tc.wantStatus, admissionStatus(t, err))
		})
	}
}

func TestAttestationPathParam(t *testing.T) {
	cases := []struct {
		name  string
		route string
		path  string
		param string
		label string
		want  string
	}{
		{name: "machine plain", route: "/machine/:id/attestation", path: "/machine/fm100abc/attestation", param: "id", label: "machineId", want: "fm100abc"},
		{name: "escaped percent stays literal", route: "/machine/:id/attestation", path: "/machine/a%2525b/attestation", param: "id", label: "machineId", want: "a%25b"},
		{name: "lowercase escape of unreserved character", route: "/machine/:id/attestation", path: "/machine/a%2db/attestation", param: "id", label: "machineId", want: "a-b"},
		{name: "escaped space", route: "/machine/:id/attestation", path: "/machine/a%20b/attestation", param: "id", label: "machineId", want: "a b"},
		{name: "escaped invalid UTF-8 is decoded for validation", route: "/machine/:id/attestation", path: "/machine/%FF/attestation", param: "id", label: "machineId", want: "\xff"},
		{name: "class unreserved escape", route: "/attestation/profile/:hardwareClass", path: "/attestation/profile/%61ny", param: "hardwareClass", label: "hardwareClass", want: "any"},
		{name: "class underscore escape", route: "/attestation/profile/:hardwareClass", path: "/attestation/profile/nvidia%5Fgb200", param: "hardwareClass", label: "hardwareClass", want: "nvidia_gb200"},
		{name: "job escaped digit", route: "/attestation/job/:jobId", path: "/attestation/job/4f0c6f0e-7f1d-4a%343-9a52-6a1f6f4c0b11", param: "jobId", label: "jobId", want: "4f0c6f0e-7f1d-4a43-9a52-6a1f6f4c0b11"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			e := echo.New()
			var got string
			var gotErr *cutil.APIError
			e.POST(tc.route, func(c echo.Context) error {
				got, gotErr = attestationPathParam(c, tc.param, tc.label)
				return nil
			})
			rec := httptest.NewRecorder()
			e.ServeHTTP(rec, httptest.NewRequest(http.MethodPost, tc.path, nil))
			require.Nil(t, gotErr)
			assert.Equal(t, tc.want, got)
		})
	}
}

func TestAttestationOperationPublicErrorRetryable(t *testing.T) {
	noRetry := false
	cases := []struct {
		name         string
		op           attestationOperation
		code         int
		wantRetry    *bool
		wantContains string
	}{
		{name: "job action 429", op: opWaiveAttestationJob, code: http.StatusTooManyRequests, wantRetry: &noRetry},
		{name: "job action 500", op: opFailAttestationJob, code: http.StatusInternalServerError, wantRetry: &noRetry},
		{name: "job action 502", op: opWaiveAttestationJob, code: http.StatusBadGateway, wantRetry: &noRetry},
		{name: "job action 503", op: opWaiveAttestationJob, code: http.StatusServiceUnavailable, wantRetry: &noRetry},
		{name: "job action 504", op: opWaiveAttestationJob, code: http.StatusGatewayTimeout, wantRetry: &noRetry},
		{name: "trigger 503 keeps the setting hint", op: opTriggerMachineAttestation, code: http.StatusServiceUnavailable, wantRetry: &noRetry, wantContains: "spdm.enabled"},
		{name: "trigger 502", op: opTriggerMachineAttestation, code: http.StatusBadGateway, wantRetry: &noRetry, wantContains: "Finding no match"},
		{name: "profile read 502 omits retryable", op: opGetAttestationProfile, code: http.StatusBadGateway},
		{name: "profile read 503 omits retryable", op: opGetAttestationProfile, code: http.StatusServiceUnavailable},
		{name: "local validation is not this path", op: opGetAttestationProfile, code: http.StatusBadRequest},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := tc.op.publicError(cutil.NewAPIError(tc.code, "backend", nil))
			assert.Equal(t, tc.code, got.Code)
			assert.Equal(t, tc.wantRetry, got.Retryable)
			if tc.wantContains != "" {
				assert.Contains(t, got.Message, tc.wantContains)
			}
		})
	}
}

const testHandlerJobID = "4f0c6f0e-7f1d-4a43-9a52-6a1f6f4c0b11"

func TestGetAllAttestationJobHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewGetAllAttestationJobHandler(f.dbSession, f.scp)

	cases := []struct {
		name         string
		query        string
		replyMsg     proto.Message
		wantStatus   int
		wantJSON     string
		wantSelector corev1.SpdmListAttestationRequestSelector
		wantSize     uint32
		wantToken    string
	}{
		{name: "empty first page", query: "siteId=" + f.siteID, replyMsg: &corev1.SpdmListAttestationResponse{}, wantStatus: http.StatusOK, wantJSON: `{"jobs":[],"nextPageToken":""}`},
		{name: "continuation with filter", query: "siteId=" + f.siteID + "&status=Passed&pageSize=10&pageToken=abc%2B1", replyMsg: &corev1.SpdmListAttestationResponse{
			Statuses:      []*corev1.SpdmAttestationJobStatus{{JobId: &corev1.UUID{Value: testHandlerJobID}, AttestationStatus: corev1.SpdmAttestationStatus_SPDM_ATT_PASSED, MachineIds: []*corev1.MachineId{{Id: "m1"}}}},
			NextPageToken: "def",
		}, wantStatus: http.StatusOK, wantSelector: corev1.SpdmListAttestationRequestSelector_SPDM_LIST_PASSED, wantSize: 10, wantToken: "abc+1",
			wantJSON: `{"jobs":[{"jobId":"` + testHandlerJobID + `","machineIds":["m1"],"attestationStatus":"Passed"}],"nextPageToken":"def"}`},
		{name: "numbered paging is not supported", query: "siteId=" + f.siteID + "&pageNumber=2", wantStatus: http.StatusBadRequest},
		{name: "zero page size", query: "siteId=" + f.siteID + "&pageSize=0", wantStatus: http.StatusBadRequest},
		{name: "empty status", query: "siteId=" + f.siteID + "&status=", wantStatus: http.StatusBadRequest},
		{name: "empty orderBy", query: "siteId=" + f.siteID + "&orderBy=", wantStatus: http.StatusBadRequest},
		{name: "repeated token", query: "siteId=" + f.siteID + "&pageToken=a&pageToken=a", wantStatus: http.StatusBadRequest},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, tc.replyMsg, nil)
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodGet, target: "/?" + tc.query})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			if tc.wantStatus != http.StatusOK {
				assert.Empty(t, f.proxied)
				return
			}
			assert.JSONEq(t, tc.wantJSON, rec.Body.String())
			var coreReq corev1.SpdmListAttestationRequest
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			assert.Equal(t, tc.wantSelector, coreReq.GetSelector())
			assert.Equal(t, tc.wantSize, coreReq.GetPageSize())
			assert.Equal(t, tc.wantToken, coreReq.GetPageToken())
		})
	}
}

func TestGetAttestationJobHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewGetAttestationJobHandler(f.dbSession, f.scp)
	detail := &corev1.SpdmGetAttestationResponse{AttestationsDetails: []*corev1.SpdmAttestationDetails{{
		MachineId: &corev1.MachineId{Id: "m1"},
		DeviceId:  "VERA_CPU_0",
		State:     `PollEvidenceCollection { task_id: "TaskService/Tasks/9", retry_count: 0 }`,
		StartedAt: timestamppb.New(time.Date(2026, 11, 20, 10, 0, 0, 0, time.UTC)),
	}}}

	cases := []struct {
		name           string
		jobID          string
		query          string
		replyMsg       proto.Message
		replyRaw       string
		replyErr       error
		wantStatus     int
		wantStarts     int
		checkRetryable bool
		wantRetryable  *bool
	}{
		{name: "populated job", jobID: testHandlerJobID, query: "siteId=" + f.siteID, replyMsg: detail, wantStatus: http.StatusOK, wantStarts: 1},
		{name: "missing job", jobID: testHandlerJobID, query: "siteId=" + f.siteID, replyErr: coreError(swe.ErrTypeNICoObjectNotFound, "no rows"), wantStatus: http.StatusNotFound, wantStarts: 1},
		{name: "empty successful reply", jobID: testHandlerJobID, query: "siteId=" + f.siteID, replyRaw: `{}`, wantStatus: http.StatusBadGateway, wantStarts: 1, checkRetryable: true},
		{name: "empty device list", jobID: testHandlerJobID, query: "siteId=" + f.siteID, replyRaw: `{"attestationsDetails":[]}`, wantStatus: http.StatusBadGateway, wantStarts: 1},
		{name: "invalid job ID", jobID: "not-a-uuid", query: "siteId=" + f.siteID, wantStatus: http.StatusBadRequest},
		{name: "foreign site", jobID: testHandlerJobID, query: "siteId=" + f.foreignSite, wantStatus: http.StatusForbidden},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.replyRaw != "" {
				f.replyRaw(tc.replyRaw)
			} else {
				f.reply(t, tc.replyMsg, tc.replyErr)
			}
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodGet, target: "/?" + tc.query, params: map[string]string{"jobId": tc.jobID}})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			require.Len(t, f.proxied, tc.wantStarts)
			assert.NotContains(t, rec.Body.String(), "TaskService")
			assertAttestationRetryable(t, rec, tc.checkRetryable, tc.wantRetryable)
			if tc.wantStatus != http.StatusOK {
				return
			}
			var coreReq corev1.UUID
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			assert.Equal(t, testHandlerJobID, coreReq.GetValue())
			assert.JSONEq(t, `{"jobId":"`+testHandlerJobID+`","devices":[{"machineId":"m1","deviceId":"VERA_CPU_0","phase":"PollEvidenceCollection",
				"startedAt":"2026-11-20T10:00:00Z","completedAt":null,"cancellationRequestedAt":null,"cancellationTarget":null}]}`, rec.Body.String())
		})
	}
}

func TestGetAllMachineAttestationStatusHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handler := NewGetAllMachineAttestationStatusHandler(f.dbSession, f.scp)
	waived := corev1.SpdmAttestationStatus_SPDM_ATT_WAIVED

	cases := []struct {
		name       string
		query      string
		replyMsg   proto.Message
		wantStatus int
		wantJSON   string
		wantType   *corev1.MachineType
	}{
		{name: "host filter", query: "siteId=" + f.siteID + "&machineType=Host", replyMsg: &corev1.ListMachineAttestationStatusesResponse{
			Statuses: []*corev1.SpdmMachineAttestationStatus{{MachineId: &corev1.MachineId{Id: "m1"}, AttestationStatus: &waived}},
		}, wantStatus: http.StatusOK, wantType: corev1.MachineType_HOST.Enum(),
			wantJSON: `{"statuses":[{"machineId":"m1","attestationStatus":"Waived","attesterSelectionStatus":null}],"nextPageToken":""}`},
		{name: "power shelves are not attestable", query: "siteId=" + f.siteID + "&machineType=PowerShelf", wantStatus: http.StatusBadRequest},
		{name: "empty status", query: "siteId=" + f.siteID + "&status=", wantStatus: http.StatusBadRequest},
		{name: "empty machineType", query: "siteId=" + f.siteID + "&machineType=", wantStatus: http.StatusBadRequest},
		{name: "empty orderBy", query: "siteId=" + f.siteID + "&orderBy=", wantStatus: http.StatusBadRequest},
		{name: "unknown query", query: "siteId=" + f.siteID + "&machineId=m1", wantStatus: http.StatusBadRequest},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, tc.replyMsg, nil)
			rec := f.serve(t, handler.Handle, attestationRequest{method: http.MethodGet, target: "/?" + tc.query})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			if tc.wantStatus != http.StatusOK {
				assert.Empty(t, f.proxied)
				return
			}
			assert.JSONEq(t, tc.wantJSON, rec.Body.String())
			var coreReq corev1.ListMachineAttestationStatusesRequest
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			require.NotNil(t, coreReq.GetFleet())
			assert.Equal(t, tc.wantType, coreReq.GetFleet().MachineType)
		})
	}
}

func TestAttestationJobActionHandler_Handle(t *testing.T) {
	f := newAttestationFixture(t)
	handle := NewAttestationJobActionHandler(f.dbSession, f.scp).Handle
	waive := `{"siteId":"` + f.siteID + `","action":"Waive"}`
	cases := []struct {
		name           string
		jobID          string
		body           string
		replyErr       error
		wantStatus     int
		wantMethod     string
		wantMessage    string
		checkRetryable bool
		wantRetryable  *bool
	}{
		{name: "waive accepted", jobID: testHandlerJobID, body: waive, wantStatus: http.StatusAccepted, wantMethod: corev1.Forge_WaiveAttestation_FullMethodName, wantMessage: opWaiveAttestationJob.accepted},
		{name: "fail accepted", jobID: testHandlerJobID, body: `{"siteId":"` + f.siteID + `","action":"Fail"}`, wantStatus: http.StatusAccepted, wantMethod: corev1.Forge_FailAttestation_FullMethodName, wantMessage: opFailAttestationJob.accepted},
		{name: "missing job", jobID: testHandlerJobID, body: waive, replyErr: coreError(swe.ErrTypeNICoObjectNotFound, "no rows"), wantStatus: http.StatusNotFound, wantMethod: corev1.Forge_WaiveAttestation_FullMethodName},
		{name: "lost reply may have committed", jobID: testHandlerJobID, body: waive, replyErr: coreError(swe.ErrTypeNICoUnavailable, "reset"), wantStatus: http.StatusServiceUnavailable, wantMethod: corev1.Forge_WaiveAttestation_FullMethodName, wantMessage: "newer competing request: do not resend it", checkRetryable: true, wantRetryable: cutil.GetPtr(false)},
		{name: "missing action", jobID: testHandlerJobID, body: `{"siteId":"` + f.siteID + `"}`, wantStatus: http.StatusBadRequest, checkRetryable: true},
		{name: "unknown action", jobID: testHandlerJobID, body: `{"siteId":"` + f.siteID + `","action":"Cancel"}`, wantStatus: http.StatusBadRequest},
		{name: "job ID in body is not a member", jobID: testHandlerJobID, body: `{"siteId":"` + f.siteID + `","action":"Waive","jobId":"` + testHandlerJobID + `"}`, wantStatus: http.StatusBadRequest},
		{name: "invalid job ID", jobID: "1", body: waive, wantStatus: http.StatusBadRequest},
		{name: "foreign site", jobID: testHandlerJobID, body: `{"siteId":"` + f.foreignSite + `","action":"Waive"}`, wantStatus: http.StatusForbidden},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f.reply(t, nil, tc.replyErr)
			if tc.replyErr == nil {
				f.replyRaw(`{}`)
			}
			var logs *bytes.Buffer
			if tc.name == "waive accepted" {
				logs = captureAttestationLog(t)
			}
			rec := f.serve(t, handle, attestationRequest{method: http.MethodPost, target: "/", contentType: "application/json", body: tc.body, params: map[string]string{"jobId": tc.jobID}})
			assert.Equal(t, tc.wantStatus, rec.Code, rec.Body.String())
			assertAttestationAttemptLog(t, logs, "requesting attestation job action", `"siteID":"`+f.siteID+`"`, `"jobID":"`+testHandlerJobID+`"`, `"action":"Waive"`)
			assertAttestationRetryable(t, rec, tc.checkRetryable, tc.wantRetryable)
			if tc.wantMethod == "" {
				assert.Empty(t, f.proxied)
				return
			}
			require.Len(t, f.proxied, 1)
			assert.Equal(t, tc.wantMethod, f.proxied[0].FullMethod)
			var coreReq corev1.UUID
			require.NoError(t, protojson.Unmarshal(f.proxied[0].RequestJSON, &coreReq))
			assert.Equal(t, testHandlerJobID, coreReq.GetValue())
			if tc.wantStatus == http.StatusAccepted {
				var resp model.APIMessageResponse
				require.NoError(t, json.Unmarshal(rec.Body.Bytes(), &resp))
				assert.Equal(t, tc.wantMessage, resp.Message)
			} else if tc.wantMessage != "" {
				assert.Contains(t, decodeAPIError(t, rec).Message, tc.wantMessage)
			}
		})
	}
}
