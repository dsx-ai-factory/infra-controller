// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package sites

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/site-manager/pkg/api"
	"github.com/NVIDIA/infra-controller/rest-api/site-manager/pkg/types"
	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

const testOTPDuration = 24 * time.Hour

// testUtils simulates a Site Manager service.
type testUtils struct {
	l        net.Listener
	srv      *httptest.Server
	forceErr bool
	// noExpiry serves Sites with a null OTP expiry, to cover error cases
	noExpiry bool
	currTime time.Time
	sites    map[string]*types.SiteGetResponse
}

func (util *testUtils) setup(t *testing.T) {
	util.sites = make(map[string]*types.SiteGetResponse)
	l, err := net.Listen("tcp", "localhost:0")
	require.NoError(t, err)
	util.l = l
	util.currTime = time.Now()

	rtr := http.NewServeMux()

	// POST /v1/site creates a new site.
	rtr.HandleFunc("POST /v1/site", func(w http.ResponseWriter, r *http.Request) {
		if util.forceErr {
			http.Error(w, "forced error", http.StatusInternalServerError)
			return
		}

		var req types.SiteCreateRequest
		content, err := io.ReadAll(r.Body)
		require.NoError(t, err)
		err = json.Unmarshal(content, &req)
		require.NoError(t, err)
		// Return an OTP and expiry
		site := &types.SiteGetResponse{OTP: "test-otp"}
		if !util.noExpiry {
			expiry := time.Now().Add(testOTPDuration)
			site.OTPExpiry = &expiry
		}
		util.sites[req.SiteUUID] = site
	})

	// GET /v1/site/{id} returns a site's OTP information.
	rtr.HandleFunc("GET /v1/site/{id}", func(w http.ResponseWriter, r *http.Request) {
		if util.forceErr {
			http.Error(w, "forced error", http.StatusNotFound)
			return
		}
		siteID := r.PathValue("id")
		resp := util.sites[siteID]
		if resp != nil {
			c, err := json.Marshal(resp)
			require.NoError(t, err)
			w.Header().Set("Content-Type", "application/json")
			_, err = w.Write(c)
			require.NoError(t, err)
		}
	})

	// DELETE /v1/site/{id} deletes a site.
	rtr.HandleFunc("DELETE /v1/site/{id}", func(w http.ResponseWriter, r *http.Request) {
		if util.forceErr {
			http.Error(w, "forced error", http.StatusNotFound)
			return
		}
		siteID := r.PathValue("id")
		delete(util.sites, siteID)
		w.WriteHeader(http.StatusOK)
	})

	// POST /v1/site/roll/{id} rolls a site.
	rtr.HandleFunc("POST /v1/site/roll/{id}", func(w http.ResponseWriter, r *http.Request) {
		if util.forceErr {
			http.Error(w, "forced error", http.StatusNotFound)
			return
		}
		siteID := r.PathValue("id")
		expiry := util.currTime.Add(testOTPDuration)
		util.sites[siteID].OTPExpiry = &expiry
		w.WriteHeader(http.StatusOK)
	})

	util.srv = httptest.NewUnstartedServer(rtr)
	util.srv.Listener = l
	util.srv.StartTLS()
}

func (util *testUtils) getURL() string {
	// Return the base URL for Site Manager operations.
	return fmt.Sprintf("https://%s/v1/site", util.l.Addr().String())
}

func (util *testUtils) teardown() {
	util.srv.Close()
}

func TestUtils(t *testing.T) {
	siteManager := &testUtils{}
	siteManager.setup(t)
	defer siteManager.teardown()

	url := siteManager.getURL()
	logger := log.With().Str("Test", "Site Manager").Logger()

	// Define our test site parameters.
	siteUUID := uuid.New().String()
	siteName := "testSite"
	provider := "testProvider"
	fcOrg := "testOrg"

	// Create a site.
	err := CreateSite(context.Background(), logger, siteUUID, siteName, provider, fcOrg, url)
	assert.NoError(t, err)

	// Roll the site.
	siteManager.currTime = time.Now().Add(240 * time.Hour)
	err = RollSite(context.Background(), logger, siteUUID, siteName, url)
	assert.NoError(t, err)

	// Retrieve OTP for the site.
	otp, expr, err := GetSiteOTP(context.Background(), logger, siteUUID, url)
	assert.NoError(t, err)
	assert.NotNil(t, otp)
	want := siteManager.currTime.Add(testOTPDuration)
	assert.True(t, expr.Equal(want), "expected %v, got %v", expr, want)

	// Delete the site.
	err = DeleteSite(context.Background(), logger, siteUUID, url)
	assert.NoError(t, err)

	// Now force errors.
	siteManager.forceErr = true

	err = CreateSite(context.Background(), logger, siteUUID, siteName, provider, fcOrg, url)
	assert.Error(t, err)

	err = RollSite(context.Background(), logger, siteUUID, siteName, url)
	assert.Error(t, err)

	_, _, err = GetSiteOTP(context.Background(), logger, siteUUID, url)
	assert.Error(t, err)

	err = DeleteSite(context.Background(), logger, siteUUID, url)
	// When DELETE receives a forced error, our helper returns ErrSiteNotFound.
	assert.Equal(t, ErrSiteNotFound, err)
}

// TestGetSiteOTPWithoutExpiry checks that a null OTP expiry is an error, even
// though the rest of the response decodes.
func TestGetSiteOTPWithoutExpiry(t *testing.T) {
	siteManager := &testUtils{noExpiry: true}
	siteManager.setup(t)
	defer siteManager.teardown()

	url := siteManager.getURL()
	logger := log.With().Str("Test", "Site Manager").Logger()
	siteUUID := uuid.New().String()

	err := CreateSite(context.Background(), logger, siteUUID, "testSite", "testProvider", "testOrg", url)
	require.NoError(t, err)

	otp, exp, err := GetSiteOTP(context.Background(), logger, siteUUID, url)
	// The message distinguishes a missing expiry from a response that failed to decode.
	assert.ErrorContains(t, err, "no OTP expiration in Site Manager response")
	assert.Nil(t, otp)
	assert.Nil(t, exp)
}

// TestSiteManagerClient_GetSiteURL checks that Site routes resolve relative
// to the configured endpoint, so a path prefix in front of /v1/site is kept.
func TestSiteManagerClient_GetSiteURL(t *testing.T) {
	const endpoint = "https://ingress.example/site-manager/v1/site"
	assert.Equal(t, endpoint, siteManagerClient.GetSiteURL(endpoint, api.CreateSiteRouteName))
	assert.Equal(t, endpoint+"/roll/site-uuid", siteManagerClient.GetSiteURL(endpoint, api.RollSiteRouteName, "site-uuid"))
}
