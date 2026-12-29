// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package config

import (
	"testing"
)

func TestHealthzConfig(t *testing.T) {
	tests := []struct {
		name     string
		host     string
		wantAddr string
	}{
		{name: "default host", wantAddr: ":6930"},
		{name: "IPv6 host", host: "::1", wantAddr: "[::1]:6930"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			cfg := NewHealthzConfig(true, tt.host, 6930)

			if cfg.Port != 6930 {
				t.Errorf("Port = %d, want 6930", cfg.Port)
			}
			if got := cfg.GetListenAddr(); got != tt.wantAddr {
				t.Errorf("GetListenAddr() = %q, want %q", got, tt.wantAddr)
			}
		})
	}
}
