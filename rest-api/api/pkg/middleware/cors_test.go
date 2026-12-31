// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package middleware

import (
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/api/pkg/api/pagination"
)

func TestCORS(t *testing.T) {
	e := echo.New()
	e.Use(CORS())
	e.GET("/", func(c echo.Context) error {
		c.Response().Header().Set(pagination.SkippedCountResponseHeaderName, "1")
		return c.NoContent(http.StatusOK)
	})

	request := httptest.NewRequest(http.MethodGet, "/", nil)
	request.Header.Set(echo.HeaderOrigin, "https://example.com")
	recorder := httptest.NewRecorder()
	e.ServeHTTP(recorder, request)

	require.Equal(t, http.StatusOK, recorder.Code)
	require.Equal(t, "1", recorder.Header().Get(pagination.SkippedCountResponseHeaderName))
	require.Contains(t, recorder.Header().Get(echo.HeaderAccessControlExposeHeaders), pagination.SkippedCountResponseHeaderName)
}
