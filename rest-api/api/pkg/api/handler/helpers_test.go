// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/DATA-DOG/go-sqlmock"
	"github.com/labstack/echo/v4"
	"github.com/rs/zerolog"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
	"github.com/uptrace/bun/dialect/pgdialect"
	"google.golang.org/protobuf/proto"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/model"
	auth "github.com/NVIDIA/infra-controller/rest-api/auth/pkg/authorization"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
	cdbm "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db/model"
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

func TestBindAndValidateQuery(t *testing.T) {
	const siteID = "550e8400-e29b-41d4-a716-446655440000"
	for _, tc := range []struct {
		name    string
		query   string
		bound   *bool
		wantErr bool
	}{
		{name: "omitted bound"},
		{name: "explicit false", query: "&bound=false", bound: proto.Bool(false)},
		{name: "explicit true", query: "&bound=true", bound: proto.Bool(true)},
		{name: "malformed escape", query: "&bound=%zz", wantErr: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			request := httptest.NewRequest(http.MethodGet, "/event?siteId="+siteID+tc.query, nil)
			c := echo.New().NewContext(request, httptest.NewRecorder())
			// Earlier middleware can cache Echo's partially parsed query. The
			// raw-query check must still reject a filter lost during that parse.
			c.QueryParams()
			var query model.APIEventPolicyQuery
			err := bindAndValidateQuery(c, &query)
			if tc.wantErr {
				require.EqualError(t, err, "failed to parse request query")
				require.Empty(t, query.SiteID, "invalid raw queries must fail before binding")
				return
			}
			require.NoError(t, err)
			require.Equal(t, siteID, query.SiteID)
			require.Equal(t, tc.bound, query.Bound)
		})
	}
}
