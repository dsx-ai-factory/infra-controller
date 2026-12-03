// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package simple

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestApiMetadata_SetDefaultSubnet(t *testing.T) {
	const pending = `{"id":"pending-subnet","name":"older claim","siteId":"site-1","vpcId":"vpc-1","status":"Pending"}`
	const ready = `{"id":"ready-subnet","name":"usable subnet","siteId":"site-1","vpcId":"vpc-1","status":"Ready"}`
	const replacement = `{"id":"replacement-subnet","name":"replacement subnet","siteId":"site-1","vpcId":"vpc-1","status":"Ready"}`
	for _, tt := range []struct {
		name, preset, wantID string
		refreshStatus        string
		refreshCode          int
		explicitReselect     bool
		refreshedWantID      string
	}{
		{name: "explicit selection is preserved", preset: "pending-subnet", wantID: "pending-subnet"},
		{
			name: "automatic default becomes ineligible", wantID: "ready-subnet",
			refreshStatus: "Deleting", refreshedWantID: "replacement-subnet",
		},
		{
			name: "automatic default disappears", wantID: "ready-subnet",
			refreshCode: http.StatusNotFound, refreshedWantID: "replacement-subnet",
		},
		{
			name: "caller explicitly reselects the cached automatic ID", wantID: "ready-subnet",
			refreshStatus: "Deleting", explicitReselect: true, refreshedWantID: "ready-subnet",
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			var refreshing atomic.Bool
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				if r.URL.Path != "/v2/org/test-org/nico/subnet" {
					assert.Equal(t, "/v2/org/test-org/nico/subnet/"+tt.wantID, r.URL.Path)
					if refreshing.Load() {
						if tt.refreshCode != 0 {
							w.WriteHeader(tt.refreshCode)
							_, _ = io.WriteString(w, `{"source":"nico","message":"Subnet not found","data":null}`)
							return
						}
						_, _ = fmt.Fprintf(w, `{"id":"ready-subnet","siteId":"site-1","vpcId":"vpc-1","status":%q}`, tt.refreshStatus)
						return
					}
					_, _ = io.WriteString(w, pending)
					return
				}
				assert.Equal(t, "site-1", r.URL.Query().Get("siteId"))
				assert.Equal(t, "vpc-1", r.URL.Query().Get("vpcId"))
				assert.Equal(t, "Ready", r.URL.Query().Get("status"))
				body := "[" + pending + "," + ready + "]"
				if r.URL.Query().Get("status") == "Ready" {
					body = "[" + ready + "]"
					if refreshing.Load() {
						body = "[" + replacement + "]"
					}
				}
				_, _ = io.WriteString(w, body)
			}))
			defer server.Close()
			client := newSimpleTestClient(server.URL)
			client.apiMetadata.VpcID = "vpc-1"
			client.SetSubnetID(tt.preset)
			err := client.apiMetadata.SetDefaultSubnet(context.Background(), client.apiClient)
			require.Nil(t, err)
			assert.Equal(t, tt.wantID, client.GetSubnetID())
			if tt.preset != "" {
				assert.Equal(t, "older claim", client.apiMetadata.SubnetName)
			}
			if tt.refreshedWantID != "" {
				if tt.explicitReselect {
					client.SetSubnetID(client.GetSubnetID())
				}
				refreshing.Store(true)
				err = client.apiMetadata.SetDefaultSubnet(context.Background(), client.apiClient)
				require.Nil(t, err)
				assert.Equal(t, tt.refreshedWantID, client.GetSubnetID())
			}
		})
	}
}
