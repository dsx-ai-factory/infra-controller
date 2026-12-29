// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package config

import (
	"net"
	"strconv"
)

// HealthzConfig holds configuration of Healthz
type HealthzConfig struct {
	Enabled bool
	Host    string
	Port    int
}

// GetListenAddr returns the host:port address to bind.
func (hccfg *HealthzConfig) GetListenAddr() string {
	return net.JoinHostPort(hccfg.Host, strconv.Itoa(hccfg.Port))
}

// NewHealthzConfig initializes and returns a configuration object for managing Healthz
func NewHealthzConfig(enabled bool, host string, port int) *HealthzConfig {
	return &HealthzConfig{
		Enabled: enabled,
		Host:    host,
		Port:    port,
	}
}
