// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// testAppendGeneratedCommandInfosExplicitPrefixInput exercises the registered
// commands so options cannot silently fall through to a handwritten wizard.
func testAppendGeneratedCommandInfosExplicitPrefixInput(t *testing.T) {
	const blockID = "8c1d1a06-90a2-4863-8ee1-6029265b9f0a"
	for _, test := range []struct {
		name       string
		command    string
		args       []string
		file       string
		method     string
		path       string
		body       string
		query      string
		input      string
		wantError  string
		wantOutput string
	}{
		{
			name:    "IP Block create flags bypass the wizard",
			command: "ip-block create",
			args:    []string{"--name", "private", "--site-id", "site-1", "--protocol-version", "IPv4", "--routing-type", "DatacenterOnly", "--prefix", "10.0.0.0", "--prefix-length", "8"},
			method:  http.MethodPost,
			path:    "/ipblock",
			body:    `{"name":"private","siteId":"site-1","protocolVersion":"IPv4","routingType":"DatacenterOnly","prefix":"10.0.0.0","prefixLength":8}`,
		},
		{
			name:    "IP Block update file preserves metadata clearing",
			command: "ip-block update",
			args:    []string{blockID},
			file:    `{"description":"","labels":{}}`,
			method:  http.MethodPatch,
			path:    "/ipblock/" + blockID,
			body:    `{"description":"","labels":{}}`,
		},
		{
			name:    "VPC Prefix JSON preserves the exact tenant allocation",
			command: "vpc-prefix create",
			args:    []string{"--data", `{"name":"private-vpc","vpcId":"vpc-1","ipBlockId":"` + blockID + `","prefix":"10.2.0.0/16"}`},
			method:  http.MethodPost,
			path:    "/vpc-prefix",
			body:    `{"name":"private-vpc","vpcId":"vpc-1","ipBlockId":"` + blockID + `","prefix":"10.2.0.0/16"}`,
		},
		{
			name: "IP Block empty scalar reaches PATCH", command: "ip-block update",
			input:  "--description '' " + blockID,
			method: http.MethodPatch, path: "/ipblock/" + blockID, body: `{"description":""}`,
		},
		{
			name: "VPC Prefix metadata clearing", command: "vpc-prefix update",
			args:   []string{"--data", `{"labels":{}}`, blockID},
			method: http.MethodPatch, path: "/vpc-prefix/" + blockID, body: `{"labels":{}}`,
		},
		{
			name: "lifecycle filter reaches list", command: "ip-block list",
			args:   []string{"--status", "Deleting", "--page-number", "1", "--output", "json"},
			method: http.MethodGet, path: "/ipblock", query: "pageNumber=1&siteId=site-1&status=Deleting",
		},
		{
			name: "help does not enter update wizard", command: "ip-block update",
			args: []string{"--help"}, wantOutput: "an empty string clears the description",
		},
		{
			name: "misplaced flags fail before prompts", command: "ip-block update",
			args: []string{blockID, "--description", ""}, wantError: "options must appear before resource IDs",
		},
		{
			name: "help cannot become a description", command: "ip-block update",
			args: []string{"--description", "--help", blockID}, wantError: "option --description requires a value",
		},
		{
			name: "positional update keeps the wizard", command: "ip-block update",
			args: []string{blockID}, wantError: "input cancelled", wantOutput: "IP block name (optional)",
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				assert.Equal(t, test.method, r.Method)
				assert.Equal(t, "/v2/org/acme/nico"+test.path, r.URL.Path)
				assert.Equal(t, test.query, r.URL.RawQuery)
				body, err := io.ReadAll(r.Body)
				assert.NoError(t, err)
				if test.body == "" {
					assert.Empty(t, body)
				} else {
					assert.JSONEq(t, test.body, string(body))
				}
				w.Header().Set("Content-Type", "application/json")
				if test.method == http.MethodGet {
					_, _ = io.WriteString(w, `[]`)
					return
				}
				_, _ = io.WriteString(w, `{"id":"`+blockID+`","status":"Provisioning"}`)
			}))
			t.Cleanup(server.Close)
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = "site-1"
			resource, _, _ := strings.Cut(test.command, " ")
			// TUI UUIDs retain the established inventory resolver; standalone UUID
			// commands are independently tested without an inventory dependency.
			session.Cache.Set(resource, []NamedItem{{ID: blockID, Name: "private"}})
			args := test.args
			if test.input != "" {
				var err error
				args, err = splitCommandArguments(test.input)
				require.NoError(t, err)
			}
			if test.file != "" {
				path := filepath.Join(t.TempDir(), "request.json")
				require.NoError(t, os.WriteFile(path, []byte(test.file), 0600))
				args = append([]string{"--data-file", path}, args...)
			}

			promptInput := "y\n"
			if test.method == "" {
				promptInput = ""
			}
			output, err := runSpecializedCommandWithInput(t, promptInput, func() error {
				return specializedRegressionCommand(t, test.command).Run(session, args)
			})
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
			} else {
				require.NoError(t, err)
			}
			if test.wantOutput != "" {
				assert.Contains(t, output, test.wantOutput)
			}
			if test.method == "" {
				assert.Zero(t, calls.Load())
				assert.NotNil(t, session.Cache.Get(resource))
			} else {
				assert.EqualValues(t, 1, calls.Load())
				if test.method != http.MethodGet {
					assert.Contains(t, output, "Provisioning")
					assert.Nil(t, session.Cache.Get(resource))
				}
			}
		})
	}
}

// testRunGeneratedTUICommandPrefixResponses checks the accepted-write boundary:
// unusable responses fail visibly but must still invalidate cached inventory.
func testRunGeneratedTUICommandPrefixResponses(t *testing.T) {
	for _, test := range []struct {
		name       string
		response   string
		wantError  string
		failOutput bool
	}{
		{name: "malformed JSON", response: "not-json", wantError: "parsing ip-block create response"},
		{name: "empty body", wantError: "parsing ip-block create response"},
		{name: "null", response: "null", wantError: "missing id"},
		{name: "missing id", response: "{}", wantError: "missing id"},
		{name: "returned values", response: `{"id":"returned-id","name":"server-name"}`},
		{name: "output failure after accepted write", response: `{"id":"returned-id","name":"server-name"}`, failOutput: true, wantError: "file already closed"},
	} {
		t.Run(test.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				assert.Equal(t, http.MethodPost, r.Method)
				assert.Equal(t, "/v2/org/acme/nico/ipblock", r.URL.Path)
				w.WriteHeader(http.StatusCreated)
				_, _ = io.WriteString(w, test.response)
			}))
			t.Cleanup(server.Close)
			session := NewSession(appcli.NewClient(server.URL, "acme", "token", nil, false), "acme", "")
			session.Scope.SiteID = "site-1"
			session.Cache.Set("ip-block", []NamedItem{{ID: "old-id", Name: "old-name"}})
			info := requireGeneratedInfo(t, "ip-block create")
			output, err := runSpecializedCommandWithInput(t, "y\n", func() error {
				if test.failOutput {
					// Closing the output after entering the command still allows
					// stdin confirmation, then exercises a committed write whose
					// JSON cannot be printed.
					require.NoError(t, os.Stdout.Close())
				}
				return runGeneratedTUICommand(session, info, []string{"--data", `{"name":"requested-name","siteId":"site-1"}`})
			})
			if test.wantError != "" {
				require.ErrorContains(t, err, test.wantError)
			} else {
				require.NoError(t, err)
				assert.Contains(t, output, "server-name")
				assert.Contains(t, output, "returned-id")
				assert.NotContains(t, output, "requested-name")
			}
			assert.EqualValues(t, 1, calls.Load())
			assert.Nil(t, session.Cache.Get("ip-block"))
		})
	}
}
