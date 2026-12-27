// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//go:build aix || darwin || dragonfly || freebsd || linux || netbsd || openbsd || solaris

package tui

import (
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os/exec"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// TestCmdVPCPrefixCreate exercises selection and allocation through the real REPL.
// A tenant-created root skips automatic allocation; provider allocations retain it.
func TestCmdVPCPrefixCreate(t *testing.T) {
	binary := buildRegressionCLI(t)
	for _, test := range []struct {
		name             string
		managed          bool
		manual           bool
		inventoryFailure bool
		value            string
		body             string
	}{
		{
			name:  "tenant root requires an exact CIDR",
			value: "10.2.0.0/16",
			body:  `{"name":"private-vpc","vpcId":"vpc-1","ipBlockId":"block-1","prefix":"10.2.0.0/16"}`,
		},
		{
			name:    "provider allocation still offers exact selection",
			managed: true,
			value:   "10.2.0.0/16",
			body:    `{"name":"private-vpc","vpcId":"vpc-1","ipBlockId":"block-1","prefix":"10.2.0.0/16"}`,
		},
		{
			name: "manual ID preserves known tenant root classification", manual: true,
			value: "10.2.0.0/16",
			body:  `{"name":"private-vpc","vpcId":"vpc-1","ipBlockId":"block-1","prefix":"10.2.0.0/16"}`,
		},
		{
			name: "manual recovery works when inventory fails", inventoryFailure: true,
			value: "10.2.0.0/16",
			body:  `{"name":"private-vpc","vpcId":"vpc-1","ipBlockId":"block-1","prefix":"10.2.0.0/16"}`,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			recorder := &cliRegressionRecorder{}
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				body, _ := io.ReadAll(r.Body)
				recorder.append(cliRegressionRequest{Method: r.Method, Path: r.URL.Path, Query: r.URL.RawQuery, Body: string(body)})
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/tenant/current":
					_, _ = io.WriteString(w, `{"id":"tenant-1"}`)
				case "/v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[{"id":"site-1","name":"site-one","status":"Registered"}]`)
				case "/v2/org/acme/nico/vpc":
					_, _ = io.WriteString(w, `[{"id":"vpc-1","name":"vpc-one","siteId":"site-1","status":"Ready","networkVirtualizationType":"FNN"}]`)
				case "/v2/org/acme/nico/ipblock":
					assert.Equal(t, "site-1", r.URL.Query().Get("siteId"))
					assert.Equal(t, "tenant-1", r.URL.Query().Get("tenantId"))
					if test.inventoryFailure {
						w.WriteHeader(http.StatusInternalServerError)
						return
					}
					_, _ = fmt.Fprintf(w, `[{"id":"wrong-site","name":"wrong","siteId":"site-2","tenantId":"tenant-1","status":"Ready","protocolVersion":"IPv4","managed":true},{"id":"block-1","name":"private","siteId":"site-1","tenantId":"tenant-1","status":"Ready","protocolVersion":"IPv4","prefix":"10.0.0.0","prefixLength":8,"managed":%t}]`, test.managed)
				case "/v2/org/acme/nico/vpc-prefix":
					if r.Method == http.MethodPost {
						_, _ = io.WriteString(w, `{"id":"prefix-1","name":"private-vpc"}`)
						return
					}
					_, _ = io.WriteString(w, `[]`)
				default:
					_, _ = io.WriteString(w, `[]`)
				}
			}))
			t.Cleanup(server.Close)
			command := exec.Command(binary, "--config", writeRegressionConfig(t, server.URL), "tui")
			command.Env = regressionEnvironment(map[string]string{"NICO_TOKEN": ptyAuthToken, "TERM": "xterm-256color"})
			terminal := startRegressionPTY(t, command)
			defer terminal.close()
			terminal.waitFor(t, "Type a command or")
			terminal.send(t, "vpc-prefix create\r")
			terminal.waitFor(t, "VPC prefix name")
			terminal.send(t, "private-vpc\r")
			if !test.inventoryFailure {
				terminal.waitFor(t, "IP block:")
				if test.manual {
					terminal.send(t, "\x1b[B")
				}
				terminal.send(t, "\r")
			}
			if test.manual || test.inventoryFailure {
				// The menu also contains "IP block ID"; wait for the input prompt.
				terminal.waitFor(t, "\x1b[1mIP block ID\x1b[0m: ")
				terminal.send(t, "block-1\r")
			}
			if test.managed || test.inventoryFailure {
				terminal.waitFor(t, "Allocation mode:")
				terminal.send(t, "\x1b[B\r")
			}
			terminal.waitFor(t, "VPC prefix CIDR")
			if !test.managed && !test.inventoryFailure {
				assert.NotContains(t, terminal.transcript(), "Allocation mode:")
			}
			terminal.send(t, test.value+"\r")
			terminal.waitFor(t, "VPC prefix created:")
			terminal.send(t, "quit\r")
			terminal.waitForExit(t)

			requests := recorder.matching(http.MethodPost, "/v2/org/acme/nico/vpc-prefix")
			require.Len(t, requests, 1)
			assert.JSONEq(t, test.body, requests[0].Body)
		})
	}
}
