// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package middleware

import (
	"testing"

	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/require"

	sc "github.com/NVIDIA/infra-controller/rest-api/api/pkg/client/site"
	cdb "github.com/NVIDIA/infra-controller/rest-api/db/pkg/db"
)

// TestResolveOrgEntity runs a fresh OrgEntityMiddleware instance on c and returns the resolved OrgEntity stored in
// the request context. Call it after setting "user" on c. Each call uses a new middleware instance, so tests never
// share a cache.
func TestResolveOrgEntity(t *testing.T, c echo.Context, dbSession *cdb.Session, scp *sc.ClientPool) *OrgEntity {
	t.Helper()
	var oe *OrgEntity
	err := OrgEntityMiddleware(dbSession, scp)(func(c echo.Context) error {
		oe = GetOrgEntity(c.Request().Context())
		return nil
	})(c)
	require.NoError(t, err)
	require.NotNil(t, oe)
	return oe
}
