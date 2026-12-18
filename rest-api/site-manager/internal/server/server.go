// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

// Package server builds Site Manager's Echo server and serves it over TLS.
package server

import (
	"context"
	"crypto/tls"
	"errors"
	"net"
	"net/http"
	"time"

	"github.com/labstack/echo/v4"
	echoMiddleware "github.com/labstack/echo/v4/middleware"
	"github.com/rs/zerolog/log"

	cotel "github.com/NVIDIA/infra-controller/rest-api/common/pkg/otel"
	"github.com/NVIDIA/infra-controller/rest-api/common/pkg/otelecho"
	commontls "github.com/NVIDIA/infra-controller/rest-api/common/pkg/tls"
	cutil "github.com/NVIDIA/infra-controller/rest-api/common/pkg/util"
	"github.com/NVIDIA/infra-controller/rest-api/site-manager/internal/middleware"
	"github.com/NVIDIA/infra-controller/rest-api/site-manager/pkg/api"
)

const (
	// serviceName identifies the server to the Echo tracing middleware.
	serviceName = "nico-rest-site-manager"

	// readTimeout, writeTimeout and idleTimeout are the http.Server limits of
	// every connection.
	readTimeout  = 5 * time.Second
	writeTimeout = 10 * time.Second
	idleTimeout  = 120 * time.Second

	// handlerTimeout cancels the request context of a slower handler.
	handlerTimeout = 5 * time.Second

	// requestBodyLimit is the largest request body accepted, `1 MiB`.
	requestBodyLimit = "1M"

	// shutdownGracePeriod limits the drain once the ServeTLS context is
	// canceled. Connections still open after it are closed. The command waits
	// `5s` after cancellation before it returns, so the drain fits inside that
	// wait.
	shutdownGracePeriod = 3 * time.Second
)

// InitSiteManagerServer returns Site Manager's Echo instance with its
// middleware and routes. Metric names start with metricsNamespace. Requests
// to siteRoutes are logged. Requests to systemRoutes, such as probes and
// scrapes, aren't, and they stay reachable without a client certificate so
// the kubelet and Prometheus can call them.
//
// identity authenticates the siteRoutes that ask for it. A nil identity
// leaves every route unauthenticated.
func InitSiteManagerServer(metricsNamespace string, systemRoutes, siteRoutes []api.Route, identity echo.MiddlewareFunc) *echo.Echo {
	e := echo.New()
	e.HideBanner = true
	e.HidePort = true
	e.HTTPErrorHandler = cutil.DefaultHTTPErrorHandler

	e.Server.ReadTimeout = readTimeout
	e.Server.WriteTimeout = writeTimeout
	e.Server.IdleTimeout = idleTimeout

	e.Use(echoMiddleware.Recover())
	if cotel.TransportEnabled() {
		e.Use(otelecho.Middleware(serviceName))
	}
	e.Use(echoMiddleware.ContextTimeout(handlerTimeout))
	e.Use(echoMiddleware.BodyLimit(requestBodyLimit))

	// Route middleware runs only for requests that match a route.
	metrics := middleware.Metrics(metricsNamespace)
	for _, route := range systemRoutes {
		e.Add(route.Method, route.Path, route.Handler.Handle, metrics)
	}
	requestLogger := middleware.Logger()
	for _, route := range siteRoutes {
		routeMiddleware := []echo.MiddlewareFunc{requestLogger, metrics}
		if route.RequireIdentity && identity != nil {
			routeMiddleware = append(routeMiddleware, identity)
		}
		e.Add(route.Method, route.Path, route.Handler.Handle, routeMiddleware...).Name = route.Name
	}

	return e
}

// ServeTLS binds addr and serves e over TLS in the background until ctx is
// canceled. Then it drains for shutdownGracePeriod. It returns the bound
// listener, so callers can learn the port when addr is ":0".
//
// The listener requests a client certificate but does not require one, so a
// caller without an identity still completes the handshake and reaches the
// unauthenticated routes. The routes that need an identity verify the
// certificate themselves.
//
// The serving keypair is reread in the background, so a renewal lands without
// a restart.
func ServeTLS(ctx context.Context, e *echo.Echo, addr, certFile, keyFile string) (net.Listener, error) {
	// Loaded before the port is bound, so an unusable keypair fails the
	// command rather than every request to a listening server. The CA path is
	// empty because the listener does not verify the chains it is handed;
	// authz verifies them against its own bundle.
	dynTLS, err := commontls.NewDynTLSCfg(keyFile, certFile, "", commontls.NewLogrusBridge(log.Logger))
	if err != nil {
		return nil, err
	}

	listener, err := net.Listen("tcp", addr)
	if err != nil {
		dynTLS.Close()
		return nil, err
	}

	e.Server.TLSConfig = dynTLS.WithTLSCfg(&tls.Config{
		MinVersion: tls.VersionTLS12,
		ClientAuth: tls.RequestClientCert,
	}).ServerCfg()

	go func() {
		log.Info().Stringer("address", listener.Addr()).Msg("serving HTTPS")
		// The paths are empty because the dynamic config already serves the
		// keypair; naming them here would load a second, never refreshed one.
		serveErr := e.Server.ServeTLS(listener, "", "")
		if serveErr != nil && !errors.Is(serveErr, http.ErrServerClosed) {
			log.Error().Err(serveErr).Msg("server stopped with an error")
		}
	}()

	go func() {
		<-ctx.Done()

		// Stopped after the drain, so a handshake still in flight keeps a
		// config to answer with.
		defer dynTLS.Close()

		shutdownCtx, cancel := context.WithTimeout(context.Background(), shutdownGracePeriod)
		defer cancel()

		log.Info().Stringer("address", listener.Addr()).Msg("shutting down the server")
		shutdownErr := e.Shutdown(shutdownCtx)
		if shutdownErr != nil {
			// Shutdown leaves the connections that missed the deadline open.
			log.Warn().Err(shutdownErr).Stringer("address", listener.Addr()).Msg("failed to shut down the server, closing it")
			closeErr := e.Close()
			if closeErr != nil {
				log.Warn().Err(closeErr).Stringer("address", listener.Addr()).Msg("failed to close the server")
			}
			return
		}
		log.Info().Stringer("address", listener.Addr()).Msg("shut down the server")
	}()

	return listener, nil
}
