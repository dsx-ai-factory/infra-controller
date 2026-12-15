// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package cli

import (
	"net/url"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	cli "github.com/urfave/cli/v2"

	"github.com/NVIDIA/infra-controller/rest-api/openapi"
)

// TestNewApp_BaseURLDefault checks that the --base-url default taken from the
// first server in the embedded spec is a URL nicocli can send requests to.
// NewApp uses that server URL verbatim, so a templated URL would fail here.
func TestNewApp_BaseURLDefault(t *testing.T) {
	app, err := NewApp(openapi.Spec)
	require.NoError(t, err)

	var baseURL string
	for _, flag := range app.Flags {
		if f, ok := flag.(*cli.StringFlag); ok && f.Name == "base-url" {
			baseURL = f.Value
		}
	}
	assert.Equal(t, "http://nico-rest-api.nico-rest.svc.cluster.local:8388", baseURL)

	parsed, err := url.Parse(baseURL)
	require.NoError(t, err)
	assert.Equal(t, "nico-rest-api.nico-rest.svc.cluster.local:8388", parsed.Host)
}
