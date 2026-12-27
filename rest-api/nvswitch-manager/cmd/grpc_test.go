// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package cmd

import (
	"context"
	"net"
	"testing"
	"time"

	"github.com/stretchr/testify/require"
	"google.golang.org/grpc"
	"google.golang.org/grpc/connectivity"
)

func TestDialNVSwitchManager(t *testing.T) {
	tests := []struct {
		name    string
		serve   bool
		timeout time.Duration
	}{
		{name: "ready plaintext server", serve: true, timeout: 5 * time.Second},
		{name: "deadline before the gRPC handshake", timeout: 100 * time.Millisecond},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			listener, err := net.Listen("tcp", "127.0.0.1:0")
			require.NoError(t, err)
			if tt.serve {
				server := grpc.NewServer()
				done := make(chan error, 1)
				go func() { done <- server.Serve(listener) }()
				t.Cleanup(func() {
					server.Stop()
					require.NoError(t, <-done)
				})
			} else {
				t.Cleanup(func() { require.NoError(t, listener.Close()) })
			}

			ctx, cancel := context.WithTimeout(t.Context(), tt.timeout)
			defer cancel()
			conn, err := dialNVSwitchManager(ctx, listener.Addr().String())
			if conn != nil {
				t.Cleanup(func() { require.NoError(t, conn.Close()) })
			}
			if !tt.serve {
				require.ErrorIs(t, err, context.DeadlineExceeded)
				require.Nil(t, conn)
				return
			}
			require.NoError(t, err)
			require.NotNil(t, conn)
			require.Equal(t, connectivity.Ready, conn.GetState())
		})
	}
}
