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
	"testing/iotest"

	"github.com/DATA-DOG/go-sqlmock"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/dialect/pgdialect"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/handler/util/common"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
	cdbp "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/paginator"
	flowv1 "github.com/NVIDIA/infra-controller/rest-api/proto/flow/gen/v1"
)

func TestPrepareProviderSiteHandler(t *testing.T) {
	tests := []struct {
		name        string
		code        int
		lookupError error
	}{
		{name: "Site access does not require Flow"},
		{name: "provider not found", code: http.StatusBadRequest},
		{name: "provider lookup failure", code: http.StatusInternalServerError, lookupError: errors.New("database connection failed")},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			db := testRackInitDB(t)
			defer db.Close()
			ctx := t.Context()
			org := "provider-site-helper-test"
			_, site, _ := testRackSetupTestData(t, db, org)
			user := testRackBuildUser(t, db, "provider-site-helper-user", org, []string{auth.ProviderAdminRole})
			site.Config = &cdbm.SiteConfig{Flow: false}
			_, err := db.DB.NewUpdate().Model(site).Column("config").WherePK().Exec(ctx)
			require.NoError(t, err)

			if tc.code != 0 {
				sqlDB, mock, mockErr := sqlmock.New()
				require.NoError(t, mockErr)
				mockDB := bun.NewDB(sqlDB, pgdialect.New())
				db = &cdb.Session{DB: mockDB}
				query := mock.ExpectQuery(`SELECT .* FROM "infrastructure_provider" AS "ip"`)
				if tc.lookupError != nil {
					query.WillReturnError(tc.lookupError)
				} else {
					query.WillReturnRows(sqlmock.NewRows([]string{"id"}))
				}
				mock.ExpectClose()
				t.Cleanup(func() {
					require.NoError(t, mockDB.Close())
					require.NoError(t, mock.ExpectationsWereMet())
				})
			}

			var logs bytes.Buffer
			resolved, apiErr := prepareProviderSiteHandler(ctx, db, user, org, site.ID.String(), zerolog.New(&logs))
			if tc.code != 0 {
				require.Nil(t, resolved)
				require.NotNil(t, apiErr)
				require.Equal(t, tc.code, apiErr.Code)
				require.Equal(t, "Failed to retrieve Infrastructure Provider for org", apiErr.Message)
				require.Nil(t, apiErr.Data)
				if tc.lookupError != nil {
					require.Contains(t, logs.String(), tc.lookupError.Error())
					require.NotContains(t, apiErr.Message, tc.lookupError.Error())
				}
				return
			}
			require.Nil(t, apiErr)
			require.NotNil(t, resolved)
			require.Equal(t, site.ID, resolved.ID)
			require.False(t, resolved.Config.Flow)
		})
	}
}

func TestPrepareFlowHandler(t *testing.T) {
	tests := []struct {
		name   string
		config *cdbm.SiteConfig
	}{
		{name: "missing config"},
		{name: "Flow disabled", config: &cdbm.SiteConfig{Flow: false}},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			db := testRackInitDB(t)
			defer db.Close()
			ctx := context.Background()
			org := "flow-helper-test"
			_, site, _ := testRackSetupTestData(t, db, org)
			user := testRackBuildUser(t, db, "flow-helper-user", org, []string{auth.ProviderAdminRole})
			site.Config = tc.config
			_, err := db.DB.NewUpdate().Model(site).Column("config").WherePK().Exec(ctx)
			require.NoError(t, err)

			// A nil pool proves rejection happens before client retrieval.
			resolved, client, apiErr := prepareFlowHandler(ctx, db, nil, user, org, site.ID.String(), zerolog.Nop())
			require.Nil(t, resolved)
			require.Nil(t, client)
			require.NotNil(t, apiErr)
			require.Equal(t, http.StatusPreconditionFailed, apiErr.Code)
			require.Equal(t, "Site does not have NICo Flow enabled", apiErr.Message)
		})
	}
}

func TestDecodedPathParam(t *testing.T) {
	for _, tc := range []struct {
		name         string
		path         string
		want         string
		wantRawPath  bool
		malformedRaw bool
	}{
		{name: "ordinary Path", path: "/rack/rack-1", want: "rack-1"},
		{name: "escaped RawPath", path: "/rack/rack-%31", want: "rack-1", wantRawPath: true},
		{name: "literal percent escape in Path", path: "/rack/rack-%2531", want: "rack-%31"},
		{name: "literal percent in Path", path: "/rack/rack-%25zz", want: "rack-%zz"},
		{name: "decode RawPath only once", path: "/rack/rack%2D%2531", want: "rack-%31", wantRawPath: true},
		{name: "escaped slash", path: "/rack/rack%2F1", want: "rack/1", wantRawPath: true},
		{name: "literal plus", path: "/rack/rack+1", want: "rack+1"},
		{name: "malformed RawPath", path: "/rack/rack-1", wantRawPath: true, malformedRaw: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := httptest.NewRequest(http.MethodGet, tc.path, nil)
			if tc.malformedRaw {
				// net/http rejects malformed escapes before routing; inject one to
				// exercise the helper's error propagation independently.
				request.URL.RawPath = "/rack/%zz"
			}
			require.Equal(t, tc.wantRawPath, request.URL.RawPath != "")
			called := false
			e := echo.New()
			e.GET("/rack/:id", func(c echo.Context) error {
				called = true
				value, err := decodedPathParam(c, "id")
				if tc.malformedRaw {
					require.Error(t, err)
					require.Empty(t, value)
				} else {
					require.NoError(t, err)
					require.Equal(t, tc.want, value)
				}
				return c.NoContent(http.StatusOK)
			})
			e.ServeHTTP(httptest.NewRecorder(), request)
			require.True(t, called, "the request must pass through Echo's router")
		})
	}
}

func TestSiteIDFromQuery(t *testing.T) {
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	for _, tc := range []struct {
		name    string
		query   string
		want    string
		wantErr bool
	}{
		{name: "extracts Site without binding other parameters", query: "siteId=" + siteID + "&bound=invalid&pageSize=invalid&unknown=value", want: siteID},
		{name: "missing Site is left to preparation", query: "bound=true"},
		{name: "invalid Site is left to preparation", query: "siteId=invalid", want: "invalid"},
		{name: "malformed query rejects partial Site extraction", query: "siteId=" + siteID + "&bound=%zz", wantErr: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := httptest.NewRequest(http.MethodGet, "/task/automation/rule?"+tc.query, nil)
			c := echo.New().NewContext(request, httptest.NewRecorder())
			// Earlier middleware may have cached a partially parsed query.
			c.QueryParams()

			value, apiErr := siteIDFromQuery(c)
			require.False(t, c.Response().Committed, "the caller owns sending the response")
			if tc.wantErr {
				require.NotNil(t, apiErr)
				require.Equal(t, http.StatusBadRequest, apiErr.Code)
				require.Equal(t, "failed to parse request query", apiErr.Message)
				require.Nil(t, apiErr.Data)
				require.Empty(t, value)
				return
			}

			require.Nil(t, apiErr)
			require.Equal(t, tc.want, value)
		})
	}
}

func TestValidateBodyRequest(t *testing.T) {
	for _, tc := range []struct {
		name        string
		query       string
		withExtra   bool
		extraErr    error
		bodyErr     error
		wantMessage string
		wantCalls   []string
	}{
		{name: "valid body without extra validation", wantCalls: []string{"body"}},
		{name: "extra validation precedes body validation", withExtra: true, wantCalls: []string{"extra", "body"}},
		{name: "malformed query stops validation", query: "?unknown=%zz", withExtra: true, wantMessage: "failed to parse request query"},
		{
			name: "unexpected query precedes other failures", query: "?siteId=invalid", withExtra: true,
			extraErr: errors.New("extra validation failed"), bodyErr: errors.New("body validation failed"),
			wantMessage: "unknown query parameter specified in request: siteId",
		},
		{
			name: "extra validation stops body validation", withExtra: true,
			extraErr: errors.New("enabled cannot be null"), bodyErr: errors.New("body validation failed"),
			wantMessage: "enabled cannot be null", wantCalls: []string{"extra"},
		},
		{
			name: "body validation failure", withExtra: true, bodyErr: errors.New("body validation failed"),
			wantMessage: "body validation failed", wantCalls: []string{"extra", "body"},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := httptest.NewRequest(http.MethodPost, "/task/automation/rule"+tc.query, nil)
			c := echo.New().NewContext(request, httptest.NewRecorder())
			c.QueryParams()
			var calls []string
			body := bodyRequestValidator(func() error {
				calls = append(calls, "body")
				return tc.bodyErr
			})
			var extraValidation func() error
			if tc.withExtra {
				extraValidation = func() error {
					calls = append(calls, "extra")
					return tc.extraErr
				}
			}

			apiErr := validateBodyRequest(c, body, extraValidation)
			require.Equal(t, tc.wantCalls, calls)
			require.False(t, c.Response().Committed, "the caller owns sending the response")
			if tc.wantMessage != "" {
				require.NotNil(t, apiErr)
				require.Equal(t, http.StatusBadRequest, apiErr.Code)
				require.Equal(t, tc.wantMessage, apiErr.Message)
				require.Nil(t, apiErr.Data)
				return
			}

			require.Nil(t, apiErr)
		})
	}
}

type bodyRequestValidator func() error

func (v bodyRequestValidator) Validate() error {
	return v()
}

func TestBindAndValidateQueryRequest(t *testing.T) {
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	for _, tc := range []struct {
		name           string
		query          string
		body           string
		paginated      bool
		orders         []string
		bound          *bool
		wantError      string
		wantPageNumber int
		wantPageSize   int
		wantOffset     int
		wantOrder      *cdbp.OrderBy
	}{
		{name: "query without pagination"},
		{name: "explicit false filter", query: "&bound=false", bound: proto.Bool(false)},
		{name: "explicit true filter", query: "&bound=true", bound: proto.Bool(true)},
		{name: "malformed query rejects cached partial parsing", query: "&bound=%zz", wantError: "failed to parse request query"},
		{name: "pagination parameters require pagination", query: "&pageSize=1", wantError: "unknown query parameter"},
		{
			name: "default pagination ignores GET body", paginated: true, orders: []string{"ID_ASC"},
			body:           `{"siteId":"foreign","pageNumber":9,"pageSize":99,"orderBy":"ID_DESC"}`,
			wantPageNumber: 1, wantPageSize: 20, wantOrder: &cdbp.OrderBy{Field: "id", Order: "ASC"},
		},
		{
			name: "explicit pagination and another allowed order", paginated: true,
			orders: []string{"ID_ASC", "HANDLED_AT_DESC"}, query: "&pageNumber=2&pageSize=3&orderBy=HANDLED_AT_DESC",
			wantPageNumber: 2, wantPageSize: 3, wantOffset: 3, wantOrder: &cdbp.OrderBy{Field: "handled_at", Order: "DESC"},
		},
		{name: "pagination without sorting", paginated: true, wantPageNumber: 1, wantPageSize: 20},
		{name: "unsupported direction", paginated: true, orders: []string{"ID_ASC"}, query: "&orderBy=ID_DESC", wantError: "unsupported orderBy"},
		{name: "DTO validation precedes pagination binding", paginated: true, query: "&trigger=unsupported&pageSize=invalid", wantError: "Trigger"},
		{name: "pagination binding failure", paginated: true, query: "&pageSize=invalid", wantError: "failed to parse pagination"},
		{name: "explicit zero page", paginated: true, query: "&pageNumber=0", wantError: "pageNumber and pageSize must be greater than zero"},
		{name: "negative page", paginated: true, query: "&pageNumber=-1", wantError: "must be greater than 0"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := httptest.NewRequest(http.MethodGet, "/task/automation/rule?siteId="+siteID+tc.query, strings.NewReader(tc.body))
			request.Header.Set(echo.HeaderContentType, echo.MIMEApplicationJSON)
			c := echo.New().NewContext(request, httptest.NewRecorder())
			c.QueryParams()
			var query model.APIAutomationRuleQuery
			var page *pagination.PageRequest
			if tc.paginated {
				page = new(pagination.PageRequest)
			}

			apiErr := bindAndValidateQueryRequest(c, &query, page, tc.orders...)
			require.False(t, c.Response().Committed, "the caller owns sending the response")
			if tc.wantError != "" {
				require.NotNil(t, apiErr)
				require.Equal(t, http.StatusBadRequest, apiErr.Code)
				require.Contains(t, apiErr.Message, tc.wantError)
				require.Nil(t, apiErr.Data)
				return
			}

			require.Nil(t, apiErr)
			require.Equal(t, siteID, query.SiteID)
			require.Equal(t, tc.bound, query.Bound)
			if page == nil {
				return
			}

			require.Equal(t, cutil.GetPtr(tc.wantPageNumber), page.PageNumber)
			require.Equal(t, cutil.GetPtr(tc.wantPageSize), page.PageSize)
			require.Equal(t, cutil.GetPtr(tc.wantOffset), page.Offset)
			require.Equal(t, cutil.GetPtr(tc.wantPageSize), page.Limit)
			require.Equal(t, tc.wantOrder, page.OrderBy)
			if tc.wantOrder == nil {
				require.Nil(t, page.OrderByStr)
			} else {
				require.Equal(t, cutil.GetPtr(tc.wantOrder.ToAPIRequest()), page.OrderByStr)
			}
		})
	}
}

func TestDecodeJSONRequest(t *testing.T) {
	for _, tc := range []struct {
		name         string
		body         string
		wantName     string
		wantValues   []string
		wantMetadata map[string]string
		wantError    string
		readError    error
		bodyLimit    int64
	}{
		{name: "plain text", body: `{"name":"Example"}`, wantName: "Example"},
		{name: "Unicode text", body: `{"name":"策略é😀"}`, wantName: "策略é😀"},
		{name: "literal replacement character", body: `{"name":"A�B"}`, wantName: "A�B"},
		{name: "escaped replacement character", body: `{"name":"A\uFFFDB"}`, wantName: "A�B"},
		{name: "surrogate pair", body: `{"name":"A\uD83D\ude00B"}`, wantName: "A😀B"},
		{name: "literal backslash escape", body: `{"name":"A\\uD800B"}`, wantName: `A\uD800B`},
		{name: "escaped quote slash and backslash", body: `{"name":"A\"B\\C\/D"}`, wantName: `A"B\C/D`},
		{name: "nested Unicode strings and keys", body: `{"values":["�","\\uDC00"],"metadata":{"雪":"\uD83D\uDE00"}}`, wantValues: []string{"�", `\uDC00`}, wantMetadata: map[string]string{"雪": "😀"}},
		{name: "malformed UTF-8 name", body: "{\"name\":\"A\xffB\"}", wantError: "valid UTF-8"},
		{name: "truncated UTF-8 sequence", body: "{\"name\":\"A\xe2\x82\"}", wantError: "valid UTF-8"},
		{name: "malformed UTF-8 nested value", body: "{\"name\":\"unchanged\",\"values\":[\"A\xffB\"]}", wantError: "valid UTF-8"},
		{name: "malformed UTF-8 key", body: "{\"metadata\":{\"A\xffB\":\"value\"}}", wantError: "valid UTF-8"},
		{name: "unpaired high surrogate", body: `{"name":"A\uD800B"}`, wantError: "unpaired Unicode surrogate"},
		{name: "unpaired low surrogate", body: `{"name":"A\uDC00B"}`, wantError: "unpaired Unicode surrogate"},
		{name: "high surrogate at end of string", body: `{"name":"\uD800"}`, wantError: "unpaired Unicode surrogate"},
		{name: "surrogate followed by non-surrogate escape", body: `{"name":"\uD800\u0041"}`, wantError: "unpaired Unicode surrogate"},
		{name: "two high surrogates", body: `{"name":"\uD800\uDBFF"}`, wantError: "unpaired Unicode surrogate"},
		{name: "escaped low surrogate is not a pair", body: `{"name":"\uD800\\uDC00"}`, wantError: "unpaired Unicode surrogate"},
		{name: "escape after escaped backslash and quote", body: `{"name":"\\\"\uD800"}`, wantError: "unpaired Unicode surrogate"},
		{name: "unpaired surrogate in nested key", body: `{"name":"unchanged","metadata":{"\uDC00":"value"}}`, wantError: "unpaired Unicode surrogate"},
		{name: "unknown field", body: `{"unknown":"Example"}`, wantError: `unknown field "unknown"`},
		{name: "invalid Unicode escape syntax", body: `{"name":"\uZZZZ"}`, wantError: "invalid"},
		{name: "empty body", wantError: "EOF"},
		{name: "multiple objects", body: `{"name":"first"}{"name":"second"}`, wantError: "one JSON object"},
		{name: "trailing null", body: `{"name":"first"} null`, wantError: "one JSON object"},
		{name: "trailing invalid text", body: `{"name":"first"} !`, wantError: "one JSON object"},
		{name: "trailing whitespace", body: "{\"name\":\"Example\"}\n\t ", wantName: "Example"},
		{name: "reader failure", readError: io.ErrUnexpectedEOF, wantError: "unexpected EOF"},
		{name: "request body limit", body: `{"name":"Example"}`, bodyLimit: 12, wantError: "request body too large"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var reader io.Reader = strings.NewReader(tc.body)
			if tc.readError != nil {
				reader = iotest.ErrReader(tc.readError)
			}
			request := httptest.NewRequest(http.MethodPost, "/task/automation/rule", reader)
			recorder := httptest.NewRecorder()
			if tc.bodyLimit > 0 {
				request.Body = http.MaxBytesReader(recorder, request.Body, tc.bodyLimit)
			}
			c := echo.New().NewContext(request, recorder)
			var body struct {
				Name     string            `json:"name"`
				Values   []string          `json:"values"`
				Metadata map[string]string `json:"metadata"`
			}
			err := decodeJSONRequest(c, &body)
			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				if tc.readError != nil {
					require.ErrorIs(t, err, tc.readError)
				}
				if tc.bodyLimit > 0 {
					var limitError *http.MaxBytesError
					require.ErrorAs(t, err, &limitError)
				}
				require.Empty(t, body.Name, "reject invalid input before populating the request")
				return
			}
			require.NoError(t, err)
			require.Equal(t, tc.wantName, body.Name)
			require.Equal(t, tc.wantValues, body.Values)
			require.Equal(t, tc.wantMetadata, body.Metadata)
		})
	}
}

func TestHashWorkflowRequest(t *testing.T) {
	for _, tc := range []struct {
		name    string
		request any
		failure bool
	}{
		{name: "successful hash", request: map[string]string{"id": "rack-17"}},
		{name: "serialization failure", request: make(chan struct{}), failure: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var logs bytes.Buffer
			hash, apiErr := hashWorkflowRequest(zerolog.New(&logs), tc.request)
			if !tc.failure {
				require.Nil(t, apiErr)
				expected, err := common.RequestSHA256(tc.request)
				require.NoError(t, err)
				require.Equal(t, expected, hash)
				require.Empty(t, logs.String())
				return
			}

			require.Empty(t, hash)
			require.NotNil(t, apiErr)
			require.Equal(t, http.StatusInternalServerError, apiErr.Code)
			require.Equal(t, "Failed to prepare workflow request", apiErr.Message)
			require.Nil(t, apiErr.Data)
			var cause *json.UnsupportedTypeError
			require.ErrorAs(t, apiErr, &cause)

			var entry map[string]any
			require.NoError(t, json.Unmarshal(logs.Bytes(), &entry))
			require.Equal(t, "error", entry["level"])
			require.Equal(t, "failed to hash workflow request", entry["message"])
			require.Contains(t, entry["error"], "json: unsupported type")
		})
	}
}

func TestConvertProtoResponse(t *testing.T) {
	for _, tc := range []struct {
		name   string
		source *flowv1.EventRule
	}{
		{name: "populates target", source: automationHandlerTestPolicy()},
		{name: "conversion failure"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var logs bytes.Buffer
			var target model.APIAutomationRule
			apiErr := convertProtoResponse(zerolog.New(&logs), &target, tc.source)
			if tc.source != nil {
				require.Nil(t, apiErr)
				require.Equal(t, tc.source.GetId().GetId(), target.ID)
				require.Equal(t, tc.source.GetName(), target.Name)
				require.Empty(t, logs.String())
				return
			}

			require.NotNil(t, apiErr)
			require.Equal(t, http.StatusInternalServerError, apiErr.Code)
			require.Equal(t, "Failed to render API response", apiErr.Message)
			require.Nil(t, apiErr.Data)
			require.EqualError(t, apiErr.Unwrap(), "missing automation rule")

			var entry map[string]any
			require.NoError(t, json.Unmarshal(logs.Bytes(), &entry))
			require.Equal(t, "error", entry["level"])
			require.Equal(t, "failed to render API response", entry["message"])
			require.Equal(t, "missing automation rule", entry["error"])
		})
	}
}
