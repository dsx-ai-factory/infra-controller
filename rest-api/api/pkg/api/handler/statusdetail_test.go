// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package handler

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"net/http/httptest"
	"testing"

	"github.com/labstack/echo/v4"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// assertSingleAPIErrorResponse checks that a handler wrote exactly one structured error
// response, and did not append a success payload after it.
func assertSingleAPIErrorResponse(t *testing.T, ec echo.Context, rec *httptest.ResponseRecorder, code int, message string) {
	t.Helper()

	assert.Equal(t, code, rec.Code)
	assert.Equal(t, rec.Code, ec.Response().Status)

	dec := json.NewDecoder(bytes.NewReader(rec.Body.Bytes()))
	apiErr := struct {
		Message string `json:"message"`
	}{}
	require.NoError(t, dec.Decode(&apiErr))
	assert.Equal(t, message, apiErr.Message)

	var extra json.RawMessage
	err := dec.Decode(&extra)
	assert.Truef(t, errors.Is(err, io.EOF), "response body has more than one JSON value: %s", rec.Body.String())
}
