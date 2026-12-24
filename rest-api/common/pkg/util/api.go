// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package util

import (
	"net/http"

	"github.com/labstack/echo/v4"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
)

const (
	// APINameContextKey is the context key for the API name
	APINameContextKey = "apiName"

	// APIErrorMessageContextKey stores the public message from every `APIError.Send`
	// call, so audit capture does not depend on Echo's response body capture limit.
	APIErrorMessageContextKey = "apiErrorMessage"

	// APIErrorInternalServer indicates an unexpected error is reported from the API
	APIErrorInternalServer = "An unexpected error occurred while processing the request"

	// APIErrorNotFound indicates that the requested path was not found
	APIErrorNotFound = "The requested path was not found"

	// MaxRequestBodyBytes is the largest request body the API accepts. The audit
	// capture uses the same limit so every accepted body is audited in full.
	MaxRequestBodyBytes = 10_000_000
)

var (
	// ErrBadRequest (400) is returned for bad request (validation)
	ErrBadRequest = echo.ErrBadRequest

	// ErrUnauthorized (401) is returned when user is not authorized
	ErrUnauthorized = echo.ErrUnauthorized

	// ErrInternal (500) is returned when an internal server error occurs
	ErrInternal = echo.ErrInternalServerError
)

// APIError represents a structured API error
type APIError struct {
	Code    int    `json:"-"`
	Source  string `json:"source"`
	Message string `json:"message"`
	Data    error  `json:"data"`
	// Omit unclassified recovery metadata to preserve existing error bodies.
	Retryable *bool `json:"retryable,omitempty"`
	cause     error
}

// Error implements the error interface so *APIError can flow through error
// channels (e.g., closures returned by WithTx). Use NewAPIErrorResponse to
// turn one into an Echo response at the API boundary.
func (a *APIError) Error() string {
	return a.Message
}

// Unwrap lets errors.Is/As inspect the private cause without exposing it in
// response data. Errors without a private cause still unwrap Data.
func (a *APIError) Unwrap() error {
	if a.cause != nil {
		return a.cause
	}
	return a.Data
}

// Diagnosis returns the error worth logging: the internal cause, or a itself
// when the cause was folded into Message and Unwrap is therefore nil.
func (a *APIError) Diagnosis() error {
	if cause := a.Unwrap(); cause != nil {
		return cause
	}
	return a
}

// NewAPIError returns an API error given appropriate params
func NewAPIError(code int, message string, data error) *APIError {
	return &APIError{
		Code:    code,
		Message: message,
		Data:    data,
	}
}

// WithCause preserves the internal error chain without changing response data.
func (a *APIError) WithCause(cause error) *APIError {
	a.cause = cause
	return a
}

// WithRetryable sets retry guidance. True permits bounded retries with backoff
// without guaranteeing success. False prohibits automatic retries.
func (a *APIError) WithRetryable(retryable bool) *APIError {
	a.Retryable = &retryable
	return a
}

// Send preserves the error metadata and sets the response's API source.
func (a *APIError) Send(c echo.Context) error {
	response := *a
	response.Source, _ = c.Get(APINameContextKey).(string)
	c.Set(APIErrorMessageContextKey, response.Message)
	cotel.RecordHTTPError(c.Request().Context(), response.Code)
	return c.JSON(response.Code, response)
}

// NewAPIErrorResponse sends an unclassified API error response.
func NewAPIErrorResponse(c echo.Context, code int, message string, data error) error {
	return NewAPIError(code, message, data).Send(c)
}

// DefaultHTTPErrorHandler is the default HTTP error handler. It sends a structured error response
//
// NOTE: In case errors happens in middleware call-chain that is returning from handler (handler ran into un-recovered error):
// When handler has already sent response (ala c.JSON()) and there is error in middleware that is returning from
// handler, then the error that global error handler received will be ignored because we have already "committed" the
// response and status code header has been sent to the client.
func DefaultHTTPErrorHandler(err error, c echo.Context) {
	if c.Response().Committed {
		return
	}

	he, ok := err.(*echo.HTTPError)
	if ok {
		if he.Internal != nil {
			if herr, sok := he.Internal.(*echo.HTTPError); sok {
				he = herr
			}
		}
	} else {
		he = &echo.HTTPError{
			Code:    http.StatusInternalServerError,
			Message: APIErrorInternalServer,
		}
	}

	e := c.Echo()

	// Issue #1426
	code := he.Code

	var message string
	var data error

	message, ok = he.Message.(string)

	if ok {
		if e.Debug {
			data = err
		}
	} else {
		message = APIErrorInternalServer
	}

	// Override 404
	switch code {
	case http.StatusNotFound:
		message = APIErrorNotFound
	case http.StatusInternalServerError:
		message = APIErrorInternalServer
	}

	// Send response
	if c.Request().Method == http.MethodHead { // Issue #608
		err = c.NoContent(code)
	} else {
		err = NewAPIErrorResponse(c, code, message, data)
	}
	if err != nil {
		e.Logger.Error(err)
	}
}
