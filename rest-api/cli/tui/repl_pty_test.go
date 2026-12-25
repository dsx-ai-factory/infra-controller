// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//go:build aix || darwin || dragonfly || freebsd || linux || netbsd || openbsd || solaris

package tui

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/creack/pty"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

const (
	ptyAuthToken              = "pty-auth-token-that-must-not-be-printed"
	ptyBMCPassword            = "pty-bmc-password-that-must-not-be-printed"
	ptyDelegationClientSecret = "pty-oauth-secret-that-must-not-be-printed"
	nonInteractiveBMCPassword = "noninteractive-password-that-must-not-be-printed"
)

type cliRegressionRequest struct {
	Method        string
	Path          string
	Query         string
	Authorization string
	Accept        string
	ContentType   string
	Body          string
}

type cliRegressionRecorder struct {
	mu       sync.Mutex
	requests []cliRegressionRequest
}

func (r *cliRegressionRecorder) append(request cliRegressionRequest) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.requests = append(r.requests, request)
}

func (r *cliRegressionRecorder) snapshot() []cliRegressionRequest {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]cliRegressionRequest(nil), r.requests...)
}

func (r *cliRegressionRecorder) matching(method, path string) []cliRegressionRequest {
	var matches []cliRegressionRequest
	for _, request := range r.snapshot() {
		if request.Method == method && request.Path == path {
			matches = append(matches, request)
		}
	}
	return matches
}

func TestTerminalEOFIsTransient(t *testing.T) {
	tests := []struct {
		name     string
		terminal bool
		hangup   bool
		want     bool
	}{
		{
			name:     "connected terminal preserves recovery across Ctrl+D",
			terminal: true,
			want:     true,
		},
		{
			name:     "disconnected terminal ends recovery instead of spinning",
			terminal: true,
			hangup:   true,
		},
		{
			name: "piped EOF ends recovery",
		},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			var input, peer *os.File
			var err error
			if test.terminal {
				peer, input, err = pty.Open()
			} else {
				input, peer, err = os.Pipe()
			}
			require.NoError(t, err)
			defer input.Close()
			defer peer.Close()
			if test.hangup {
				require.NoError(t, peer.Close())
			}
			transient, checkErr := terminalEOFIsTransient(input)
			require.NoError(t, checkErr)
			assert.Equal(t, test.want, transient)
		})
	}
}

func TestCLIRegression_RealTerminalAndNonInteractive(t *testing.T) {
	binaryPath := buildRegressionCLI(t)

	t.Run("oversized boot input cannot reach REPL or parent shell", func(t *testing.T) {
		recorder := &cliRegressionRecorder{}
		server := httptest.NewServer(newInteractiveRegressionHandler(recorder))
		defer server.Close()

		configPath := writeRegressionConfig(t, server.URL)
		command := exec.Command("/bin/sh", "-i")
		markerPath := filepath.Join(t.TempDir(), "queued-input-executed")
		completionPath := filepath.Join(t.TempDir(), "shell-check-complete")
		command.Env = regressionEnvironment(map[string]string{
			"NICO_TOKEN": ptyAuthToken,
			"TERM":       "xterm-256color",
			"PS1":        "regression-shell> ",
			"HISTFILE":   "/dev/null",
			"ENV":        "/dev/null",
		})
		terminal := startRegressionPTY(t, command)
		defer terminal.close()
		terminal.waitFor(t, "regression-shell> ")
		terminal.send(t, shellQuoteCLIArg(binaryPath)+" --config "+shellQuoteCLIArg(configPath)+" tui\r")
		terminal.waitFor(t, "Type a command or")
		terminal.send(t, "scope site site-one\r")
		terminal.waitFor(t, "Scope set: site =")
		terminal.send(t, "instance create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Machine")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Instance name")
		terminal.send(t, "oversized-script-instance\r")
		terminal.waitFor(t, "Select an existing operating system?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "iPXE script or URL")
		terminal.send(t, "#!ipxe\n")

		// Short lines and paced writes avoid canonical terminal input limits.
		used := len("#!ipxe")
		for used+1000 <= maxIPXEScriptBytes {
			terminal.send(t, strings.Repeat("#", 999)+"\n")
			used += 1000
			time.Sleep(time.Millisecond)
		}
		remaining := maxIPXEScriptBytes - used
		if remaining > 0 {
			terminal.send(t, strings.Repeat("#", remaining-1)+"\n")
		}
		// A dot at the end of the rejected line must not finish recovery.
		// Both subsequent lines are script content, not commands to execute.
		terminal.send(t, "xx.\n")
		terminal.waitFor(t, "discarding remaining input")
		terminal.sendBytes(t, []byte{KeyCtrlD})
		terminal.send(t, "org set unintended-review-org\necho shell-ran > "+shellQuoteCLIArg(markerPath)+"\n.\n")
		terminal.waitFor(t, "input exceeds")
		terminal.send(t, "quit\r")
		terminal.waitFor(t, "regression-shell> ")
		terminal.send(t, "echo complete > "+shellQuoteCLIArg(completionPath)+"\r")
		require.Eventually(t, func() bool {
			_, err := os.Stat(completionPath)
			return err == nil
		}, 3*time.Second, 10*time.Millisecond, "parent shell must finish processing queued input")
		_, markerErr := os.Stat(markerPath)
		assert.True(t, os.IsNotExist(markerErr), "rejected script ran in the parent shell: %v", markerErr)
		assert.NotContains(t, terminal.transcript(), "Org set to:")
		assert.NotContains(t, terminal.transcript(), "interactive session stopped after oversized input")
		assert.Empty(t, recorder.matching(http.MethodPost, "/v2/org/acme/nico/instance"))
		terminal.send(t, "exit 0\r")
		terminal.waitForExit(t)
	})

	t.Run("interactive PTY exercises navigation scopes generated forms and secrets", func(t *testing.T) {
		recorder := &cliRegressionRecorder{}
		server := httptest.NewServer(newInteractiveRegressionHandler(recorder))
		defer server.Close()

		configPath := writeRegressionConfig(t, server.URL)
		command := exec.Command(binaryPath, "--config", configPath, "tui")
		command.Env = regressionEnvironment(map[string]string{
			"NICO_TOKEN":     ptyAuthToken,
			"TERM":           "xterm-256color",
			"COLORTERM":      "truecolor",
			"CLICOLOR_FORCE": "1",
		})

		terminal := startRegressionPTY(t, command)
		defer terminal.close()

		terminal.waitFor(t, "NICo Interactive Mode")
		terminal.waitFor(t, "Type a command or")

		// Command discovery, autocomplete, help, unknown-command recovery, and
		// Ctrl+C line clearing all go through the real raw-mode REPL.
		terminal.send(t, "hel\t\r")
		terminal.waitFor(t, "KEYBINDINGS")
		helpTranscript := terminal.transcript()
		assert.Regexp(t, `machine power\s+Machine power control`, helpTranscript)
		assert.Regexp(
			t,
			`machine power-control-machine machine-power-control-machine\s+Machine power control`,
			helpTranscript,
		)
		terminal.send(t, "definitely-not-a-command\r")
		terminal.waitFor(t, "unknown command: definitely-not-a-command")
		terminal.send(t, "discard-this-line")
		terminal.sendBytes(t, []byte{KeyCtrlC})
		terminal.send(t, "scope\r")
		terminal.waitFor(t, "No scope set.")

		// Once Tab has filled in a command, Up opens history. Selecting an
		// entry restores the REPL terminal and runs the recalled command.
		terminal.send(t, "hel\t")
		terminal.sendBytes(t, []byte{KeyEscape, '[', 'A'})
		terminal.waitFor(t, "History")
		terminal.send(t, "\r")
		terminal.waitFor(t, "scope")
		terminal.send(t, "\r")
		terminal.waitFor(t, "No scope set.")

		// VPC prefix creation must offer only Ready tenant-owned IP blocks.
		terminal.send(t, "scope site site-one\r")
		terminal.waitFor(t, "Scope set: site =")
		terminal.send(t, "vpc-prefix create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "vpc-two\r")
		terminal.waitFor(t, "VPC prefix name")
		terminal.send(t, "tenant-ipv6-prefix\r")
		terminal.waitFor(t, "IP block:")
		terminal.waitFor(t, "tenant-ready-v6")
		prefixPickerTranscript := terminal.transcript()
		// The two spaces after the IPv4 block name keep this check distinct
		// from the similarly named tenant-ready-v6 row.
		assert.Contains(t, prefixPickerTranscript, "tenant-ready  ")
		assert.Contains(t, prefixPickerTranscript, "tenant-ready-v6")
		assert.NotContains(t, prefixPickerTranscript, "provider-ready")
		assert.NotContains(t, prefixPickerTranscript, "tenant-pending")
		terminal.send(t, "tenant-ready-v6\r")
		terminal.waitFor(t, "Allocation mode:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IPv6 prefix length (8-63)")
		terminal.send(t, "63\r")
		terminal.waitFor(t, "VPC prefix created: tenant-ipv6-prefix")

		// Subnet creation must carry the selected Ethernet virtualizer VPC,
		// tenant IPv4 block, and prefix length through the real terminal flow.
		terminal.send(t, "subnet create\r")
		terminal.waitFor(t, "Ready Ethernet virtualizer VPC:")
		terminal.send(t, "vpc-one\r")
		terminal.waitFor(t, "Subnet name")
		terminal.send(t, "tenant-subnet-created\r")
		terminal.waitFor(t, "Description (optional)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IPv4 prefix length (8-30)")
		terminal.send(t, "24\r")
		terminal.waitFor(t, "Tenant IPv4 Block:")
		terminal.send(t, "tenant-ready\r")
		terminal.waitFor(t, "IPv4 Subnet created: tenant-subnet-created")

		// Instance creation must stop before the API request when the selected
		// VPC has no prefixes to attach as an interface.
		terminal.send(t, "instance create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "vpc-two\r")
		terminal.waitFor(t, "Machine")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Instance name")
		terminal.send(t, "no-prefix-instance\r")
		terminal.waitFor(t, "Select an existing operating system?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "no Ready VPC prefixes available for selected VPC")

		// A lone Escape must cancel a real selector without waiting forever.
		terminal.send(t, "scope site\r")
		terminal.waitFor(t, "Site:")
		terminal.sendBytes(t, []byte{KeyEscape})
		terminal.waitFor(t, "selection cancelled")

		// Direct name resolution, dependent VPC scope, scope display, and clear.
		terminal.send(t, "scope site site-one\r")
		terminal.waitFor(t, "Scope set: site =")
		terminal.send(t, "scope vpc vpc-one\r")
		terminal.waitFor(t, "Scope set: vpc =")
		terminal.send(t, "scope\r")
		terminal.waitFor(t, "vpc-one")
		terminal.send(t, "scope clear\r")
		terminal.waitFor(t, "Scope cleared.")
		terminal.send(t, "scope\r")
		terminal.waitFor(t, "No scope set.")

		// Specialized instance creation must select the network resource that
		// matches the chosen VPC's virtualization type and excludes non-Ready
		// resources. The Ethernet VPC has two Ready and one Pending subnet;
		// only its first interface is physical.
		terminal.send(t, "scope site site-one\r")
		terminal.waitFor(t, "Scope set: site =")
		ethernetCommandStart := len(terminal.transcript())
		terminal.send(t, "instance create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Machine")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Instance name")
		terminal.send(t, "ethernet-instance\r")
		terminal.waitFor(t, "Select an existing operating system?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "iPXE script or URL")
		terminal.send(t, "\r")
		terminal.waitFor(t, "(required)")
		terminal.waitFor(t, "iPXE script or URL")
		terminal.send(t, "{}\r")
		terminal.waitFor(t, "(enter a script starting with #!ipxe or an absolute HTTP(S) URL)")
		terminal.waitFor(t, "iPXE script or URL")
		terminal.send(t, "https://example.test/boot.ipxe?token=boot-token\r")
		terminal.waitFor(t, "User data (optional)")
		terminal.send(t, "#cloud-config password=cloud-secret\r")
		terminal.waitFor(t, "Enable phone home?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "Subnet for Ethernet interface:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Add another Ethernet interface (have 1)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "Virtual function ID (0-15)")
		terminal.send(t, "7\r")
		terminal.waitFor(t, "Add another Ethernet interface (have 2)?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "Configure an InfiniBand interface?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "InfiniBand partition for interface ConnectX-7 0:")
		terminal.send(t, "training-partition\r")
		terminal.waitFor(t, "Configure another InfiniBand interface?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "InfiniBand partition for interface ConnectX-7 2:")
		terminal.send(t, "storage-partition\r")
		terminal.waitFor(t, "Instance created: ethernet-instance")
		ethernetTranscript := terminal.transcript()[ethernetCommandStart:]
		assert.NotContains(t, ethernetTranscript, "pending-subnet")
		assert.NotContains(t, ethernetTranscript, "Allow override at instance creation?")
		assert.Contains(t, ethernetTranscript, "--data")
		assert.Contains(t, ethernetTranscript, "Boot data omitted; add an operating system or iPXE script before replaying this command.")
		ethernetLogStart := strings.Index(ethernetTranscript, "INFO:")
		require.NotEqual(t, -1, ethernetLogStart)
		ethernetLog := ethernetTranscript[ethernetLogStart:]
		assert.NotContains(t, ethernetLog, "ipxeScript")
		assert.NotContains(t, ethernetLog, "userData")
		assert.NotContains(t, ethernetLog, "boot-token")
		assert.NotContains(t, ethernetLog, "cloud-secret")
		assert.Contains(t, ethernetTranscript, `"interfaces":[{"isPhysical":true,"subnetId":"subnet-1"},{"isPhysical":false,"subnetId":"subnet-2","virtualFunctionId":7}]`)
		assert.Contains(t, ethernetTranscript, `"infinibandInterfaces":[{"device":"ConnectX-7","deviceInstance":0,"isPhysical":true,"partitionId":"ib-partition-1"},{"device":"ConnectX-7","deviceInstance":2,"isPhysical":true,"partitionId":"ib-partition-2"}]`)

		// An FNN VPC on a dual-DPU machine requires one physical interface
		// per DPU. Additional interfaces on a DPU are virtual and carry the
		// selected capability name, device instance, and required VF ID.
		fnnCommandStart := len(terminal.transcript())
		terminal.send(t, "instance create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "vpc-two\r")
		terminal.waitFor(t, "Machine")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Instance name")
		terminal.send(t, "fnn-instance\r")
		terminal.waitFor(t, "Select an existing operating system?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "VPC prefix for DPU 0 physical interface:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IP address (optional; leave blank to auto-assign from an available IP in the VPC prefix)")
		terminal.send(t, "10.0.0.11\r")
		terminal.waitFor(t, "Add a virtual function for DPU 0 (configured functions: 1)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "VPC prefix for DPU 0 virtual interface:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IP address (optional; leave blank to auto-assign from an available IP in the VPC prefix)")
		terminal.send(t, "10.0.0.13\r")
		terminal.waitFor(t, "Virtual function ID for DPU 0 (0-15)")
		terminal.send(t, "3\r")
		terminal.waitFor(t, "Add a virtual function for DPU 0 (configured functions: 2)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "VPC prefix for DPU 0 virtual interface:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IP address (optional; leave blank to auto-assign from an available IP in the VPC prefix)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Virtual function ID for DPU 0 (0-15)")
		terminal.send(t, "4\r")
		terminal.waitFor(t, "Add a virtual function for DPU 0 (configured functions: 3)?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "Configure DPU 1?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "VPC prefix for DPU 1 physical interface:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IP address (optional; leave blank to auto-assign from an available IP in the VPC prefix)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Add a virtual function for DPU 1 (configured functions: 1)?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "Instance created: fnn-instance")
		fnnTranscript := terminal.transcript()[fnnCommandStart:]
		assert.Contains(t, fnnTranscript, `"device":"dual-dpu-network"`)
		assert.Contains(t, fnnTranscript, `"deviceInstance":0`)
		assert.Contains(t, fnnTranscript, `"deviceInstance":1`)
		assert.Contains(t, fnnTranscript, `"virtualFunctionId":3`)
		assert.Contains(t, fnnTranscript, `"virtualFunctionId":4`)

		// Without a qualifying multi-DPU capability, FNN uses the shared
		// single-device behavior: exactly one physical interface, followed
		// by zero or more virtual interfaces with required VF IDs.
		fnnFallbackCommandStart := len(terminal.transcript())
		terminal.send(t, "instance create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "vpc-two\r")
		terminal.waitFor(t, "Machine")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Instance name")
		terminal.send(t, "fnn-fallback-instance\r")
		terminal.waitFor(t, "Select an existing operating system?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "VPC prefix for Ethernet interface:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IP address (optional; leave blank to auto-assign from an available IP in the VPC prefix)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Add another Ethernet interface (have 1)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "VPC prefix for Ethernet interface:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "IP address (optional; leave blank to auto-assign from an available IP in the VPC prefix)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Virtual function ID (0-15)")
		terminal.send(t, "5\r")
		terminal.waitFor(t, "Add another Ethernet interface (have 2)?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "Instance created: fnn-fallback-instance")
		fnnFallbackTranscript := terminal.transcript()[fnnFallbackCommandStart:]
		assert.Contains(t, fnnFallbackTranscript, `"interfaces":[{"isPhysical":true,"vpcPrefixId":"vpc-prefix-1"},{"isPhysical":false,"virtualFunctionId":5,"vpcPrefixId":"vpc-prefix-1"}]`)
		assert.NotContains(t, fnnFallbackTranscript, `"device"`)
		assert.Contains(t, fnnFallbackTranscript, `"virtualFunctionId":5`)

		// Flat VPCs skip subnet and VPC-prefix selection and ask NICo to
		// resolve the host's underlay interfaces automatically.
		flatCommandStart := len(terminal.transcript())
		terminal.send(t, "instance create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "flat\r")
		terminal.waitFor(t, "Machine")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Instance name")
		terminal.send(t, "flat-instance\r")
		terminal.waitFor(t, "iPXE script or URL")
		terminal.send(t, "#!ipxe\r\rset token script-token\rchain https://example.test/boot.ipxe?token=${token}\r.\r")
		terminal.waitFor(t, "User data (optional)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Enable phone home?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "Instance created: flat-instance")
		flatTranscript := terminal.transcript()[flatCommandStart:]
		assert.NotContains(t, flatTranscript, "Select an existing operating system?")
		assert.NotContains(t, flatTranscript, "Subnet for Ethernet interface:")
		assert.NotContains(t, flatTranscript, "VPC prefix for Ethernet interface:")
		flatLogStart := strings.Index(flatTranscript, "INFO:")
		require.NotEqual(t, -1, flatLogStart)
		flatLog := flatTranscript[flatLogStart:]
		assert.NotContains(t, flatLog, "ipxeScript")
		assert.NotContains(t, flatLog, "script-token")
		assert.NotContains(t, flatLog, "userData")

		// A Tenant without effective TargetedInstanceCreation at the selected
		// Site must fail locally before the TUI offers the Machine picker.
		terminal.send(t, "scope site site-two\r")
		terminal.waitFor(t, "Scope set: site =")
		nonTargetedCommandStart := len(terminal.transcript())
		terminal.send(t, "instance create\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "allocated\r")
		terminal.waitFor(t, "current tenant does not have effective targeted instance creation permission for the selected site")
		nonTargetedTranscript := terminal.transcript()[nonTargetedCommandStart:]
		assert.NotContains(t, nonTargetedTranscript, "Machine")
		terminal.send(t, "scope clear\r")
		terminal.waitFor(t, "Scope cleared.")

		// Both the concise alias and exact generated path remain discoverable,
		// complete machine names, and dispatch the same REST operation.
		for _, commandName := range []string{
			"machine power",
			"machine power-control-machine machine-power-control-machine",
		} {
			terminal.send(t, commandName+" --action ForceRestart host")
			terminal.waitFor(t, commandName+" --action ForceRestart host-one")
			terminal.send(t, "\t\r")
			terminal.waitFor(t, "Run "+commandName+" (PATCH)?")
			terminal.send(t, "y\r")
			terminal.waitFor(t, `"status": "accepted"`)
		}

		// Explicit Machine force deletion states the attached-workload restriction
		// and sends force=true only after both confirmations.
		machineDeleteStart := len(terminal.transcript())
		terminal.send(t, "machine delete --force host")
		terminal.waitFor(t, "machine delete --force host-one")
		terminal.send(t, "\t\r")
		terminal.waitFor(t, "Force delete Machine machine-1?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "Run machine delete (DELETE)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "Deletion request was accepted")
		machineDeleteTranscript := terminal.transcript()[machineDeleteStart:]
		assert.Contains(t, machineDeleteTranscript, "Allocation capacity would be insufficient")
		assert.Contains(t, machineDeleteTranscript, "Attached Instances require --allow-delete-with-instance")

		// Flags preceding a generated path argument must not disable
		// resource-name completion, and the structured API error must render.
		terminal.send(t, "machine status-history --page-size 10 host")
		terminal.waitFor(t, "machine status-history --page-size 10 host-one")
		terminal.send(t, "\t\r")
		terminal.waitFor(t, "API error 422: history unavailable")

		// Resolve both parent and nested path values by their selectable names.
		terminal.send(t, "dpu-extension-service version get\r")
		terminal.waitFor(t, "Dpu extension service id:")
		terminal.send(t, "telemetry\r")
		terminal.waitFor(t, "Version:")
		terminal.send(t, "v1\r")
		terminal.waitFor(t, `"version": "v1"`)

		// Keep a pre-existing specialized list handler on the same real
		// terminal path as generated commands.
		terminal.send(t, "site list\r")
		terminal.waitFor(t, "site-two")

		// Raw JSON remains an escape hatch and mutations still require an
		// explicit confirmation. The cancelled attempt must not reach the API.
		terminal.send(t, `vpc-peering create --data '{"siteId":"site-1","vpc1Id":"vpc-1","vpc2Id":"vpc-2"}'`+"\r")
		terminal.waitFor(t, "Run vpc-peering create (POST)?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "nico:acme")

		// Choosing exactly two VPCs preserves the original guided workflow.
		terminal.send(t, "vpc-peering create\r")
		terminal.waitFor(t, "VPC peering creation requires a site")
		terminal.waitFor(t, "Site:")
		terminal.send(t, "site-one\r")
		terminal.waitFor(t, "VPC selection")
		terminal.send(t, "Choose VPCs\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "vpc-one\r")
		terminal.waitFor(t, "VPC:")
		terminal.send(t, "vpc-two\r")
		terminal.waitFor(t, "Add another VPC (selected 2)?")
		terminal.send(t, "n\r")
		terminal.waitFor(t, "Selected VPCs (2)")
		terminal.waitFor(t, "Peerings to create (1)")
		terminal.waitFor(t, "Create 1 VPC peering(s)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "Summary: created 1, skipped 0, failed 0")

		// Selecting all same-site VPCs previews every unique pair and skips the
		// peering created by the preceding two-VPC workflow.
		terminal.send(t, "vpc-peering create\r")
		terminal.waitFor(t, "VPC selection")
		terminal.send(t, "Select all\r")
		terminal.waitFor(t, "Selected VPCs (3)")
		terminal.waitFor(t, "Peerings to create (2)")
		terminal.waitFor(t, "Existing peerings to skip (1)")
		terminal.waitFor(t, "Create 2 VPC peering(s)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "Summary: created 2, skipped 1, failed 0")

		// Generated enum and secret fields use the guided form. Optional
		// free-form fields can be skipped, and terminal password input is not
		// echoed.
		terminal.send(t, "bmc-credential create\r")
		terminal.waitFor(t, "Request body input")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Kind")
		terminal.send(t, "SiteWideRoot\r")
		terminal.waitFor(t, "Mac address (optional)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Password")
		terminal.waitForEchoDisabled(t)
		terminal.send(t, ptyBMCPassword+"\r")
		terminal.waitFor(t, "Username (optional)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Run bmc-credential create (PUT)?")
		terminal.send(t, "y\r")
		terminal.waitFor(t, `"id": "credential-1"`)

		// The pre-existing specialized tenant-identity form is also reachable
		// through a generated alias; its write-only client secret must use the
		// same no-echo terminal behavior.
		terminal.send(t, "tenant-identity token-delegation update\r")
		terminal.waitFor(t, "tokenEndpoint")
		terminal.send(t, "https://exchange.example.test/token\r")
		terminal.waitFor(t, "subjectTokenAudience")
		terminal.send(t, "spiffe://example.test/workload\r")
		terminal.waitFor(t, "clientSecretBasic")
		terminal.send(t, "y\r")
		terminal.waitFor(t, "clientSecretBasic.clientId")
		terminal.send(t, "nicocli-regression\r")
		terminal.waitFor(t, "clientSecretBasic.clientSecret")
		terminal.waitForEchoDisabled(t)
		terminal.send(t, ptyDelegationClientSecret+"\r")
		terminal.waitFor(t, "Token delegation saved")

		terminal.send(t, "env --mask\r")
		terminal.waitFor(t, "REDACTED")
		terminal.send(t, "exit\r")
		terminal.waitFor(t, "Goodbye.")
		terminal.waitForExit(t)

		transcript := terminal.transcript()
		assert.NotContains(t, transcript, ptyAuthToken)
		assert.NotContains(t, transcript, ptyBMCPassword)
		assert.NotContains(t, transcript, ptyDelegationClientSecret)

		requests := recorder.snapshot()
		require.NotEmpty(t, requests)
		for _, request := range requests {
			assert.Equal(t, "Bearer "+ptyAuthToken, request.Authorization, request.Path)
			assert.Equal(t, "application/json", request.Accept, request.Path)
			if request.Body != "" {
				assert.Equal(t, "application/json", request.ContentType, request.Path)
			}
		}

		historyRequests := recorder.matching(
			http.MethodGet,
			"/v2/org/acme/nico/machine/machine-1/status-history",
		)
		require.Len(t, historyRequests, 1)
		assert.Contains(t, historyRequests[0].Query, "pageSize=10")

		powerRequests := recorder.matching(
			http.MethodPatch,
			"/v2/org/acme/nico/machine/machine-1/power",
		)
		require.Len(t, powerRequests, 2)
		for _, request := range powerRequests {
			assert.JSONEq(t, `{"action":"ForceRestart"}`, request.Body)
		}

		machineDeleteRequests := recorder.matching(
			http.MethodDelete,
			"/v2/org/acme/nico/machine/machine-1",
		)
		require.Len(t, machineDeleteRequests, 1)
		assert.Equal(t, "force=true", machineDeleteRequests[0].Query)

		versionRequests := recorder.matching(
			http.MethodGet,
			"/v2/org/acme/nico/dpu-extension-service/service-1/version/v1",
		)
		require.Len(t, versionRequests, 1)

		peeringRequests := recorder.matching(
			http.MethodPost,
			"/v2/org/acme/nico/vpc-peering",
		)
		require.Len(t, peeringRequests, 3, "cancelled and existing peerings must not reach the API")
		peeringBodies := make([]string, len(peeringRequests))
		for i, request := range peeringRequests {
			peeringBodies[i] = request.Body
		}
		assert.ElementsMatch(t, []string{
			`{"siteId":"site-1","vpc1Id":"vpc-1","vpc2Id":"vpc-2"}`,
			`{"siteId":"site-1","vpc1Id":"vpc-1","vpc2Id":"vpc-flat"}`,
			`{"siteId":"site-1","vpc1Id":"vpc-2","vpc2Id":"vpc-flat"}`,
		}, peeringBodies)

		prefixRequests := recorder.matching(
			http.MethodPost,
			"/v2/org/acme/nico/vpc-prefix",
		)
		require.Len(t, prefixRequests, 1)
		assert.JSONEq(
			t,
			`{"name":"tenant-ipv6-prefix","vpcId":"vpc-2","ipBlockId":"tenant-ready-v6-id","prefixLength":63}`,
			prefixRequests[0].Body,
		)

		subnetCreateRequests := recorder.matching(
			http.MethodPost,
			"/v2/org/acme/nico/subnet",
		)
		require.Len(t, subnetCreateRequests, 1)
		assert.JSONEq(
			t,
			`{"name":"tenant-subnet-created","vpcId":"vpc-1","ipv4BlockId":"tenant-ready-id","prefixLength":24}`,
			subnetCreateRequests[0].Body,
		)

		instanceRequests := recorder.matching(
			http.MethodPost,
			"/v2/org/acme/nico/instance",
		)
		require.Len(t, instanceRequests, 4) // no request sent for instance create without a VPC prefix (otherwise would be 5)
		assert.JSONEq(
			t,
			`{
				"name":"ethernet-instance",
				"machineId":"machine-1",
				"vpcId":"vpc-1",
				"ipxeScript":"https://example.test/boot.ipxe?token=boot-token",
				"userData":"#cloud-config password=cloud-secret",
				"phoneHomeEnabled":true,
				"interfaces":[
					{"subnetId":"subnet-1","isPhysical":true},
					{"subnetId":"subnet-2","isPhysical":false,"virtualFunctionId":7}
				],
				"infinibandInterfaces":[
					{"partitionId":"ib-partition-1","device":"ConnectX-7","deviceInstance":0,"isPhysical":true},
					{"partitionId":"ib-partition-2","device":"ConnectX-7","deviceInstance":2,"isPhysical":true}
				]
			}`,
			instanceRequests[0].Body,
		)
		assert.NotContains(t, instanceRequests[0].Body, "vpcPrefixId")
		assert.JSONEq(
			t,
			`{
				"name":"fnn-instance",
				"machineId":"machine-1",
				"vpcId":"vpc-2",
				"operatingSystemId":"os-1",
				"interfaces":[
					{"vpcPrefixId":"vpc-prefix-1","ipAddress":"10.0.0.11","device":"dual-dpu-network","deviceInstance":0,"isPhysical":true},
					{"vpcPrefixId":"vpc-prefix-1","ipAddress":"10.0.0.13","device":"dual-dpu-network","deviceInstance":0,"isPhysical":false,"virtualFunctionId":3},
					{"vpcPrefixId":"vpc-prefix-1","device":"dual-dpu-network","deviceInstance":0,"isPhysical":false,"virtualFunctionId":4},
					{"vpcPrefixId":"vpc-prefix-1","device":"dual-dpu-network","deviceInstance":1,"isPhysical":true}
				]
			}`,
			instanceRequests[1].Body,
		)
		assert.JSONEq(
			t,
			`{
				"name":"fnn-fallback-instance",
				"machineId":"machine-1",
				"vpcId":"vpc-2",
				"operatingSystemId":"os-1",
				"interfaces":[
					{"vpcPrefixId":"vpc-prefix-1","isPhysical":true},
					{"vpcPrefixId":"vpc-prefix-1","isPhysical":false,"virtualFunctionId":5}
				]
			}`,
			instanceRequests[2].Body,
		)
		assert.JSONEq(
			t,
			`{"name":"flat-instance","machineId":"machine-1","vpcId":"vpc-flat","autoNetwork":true,"ipxeScript":"#!ipxe\n\nset token script-token\nchain https://example.test/boot.ipxe?token=${token}","phoneHomeEnabled":false}`,
			instanceRequests[3].Body,
		)
		assert.NotContains(t, instanceRequests[3].Body, "interfaces")
		machineDetailRequests := recorder.matching(
			http.MethodGet,
			"/v2/org/acme/nico/machine/machine-1",
		)
		require.Len(t, machineDetailRequests, 5)
		infiniBandPartitionRequests := recorder.matching(
			http.MethodGet,
			"/v2/org/acme/nico/infiniband-partition",
		)
		require.Len(t, infiniBandPartitionRequests, 1)
		assert.Contains(t, infiniBandPartitionRequests[0].Query, "orderBy=NAME_ASC")
		assert.Contains(t, infiniBandPartitionRequests[0].Query, "siteId=site-1")
		assert.Contains(t, infiniBandPartitionRequests[0].Query, "status=Ready")
		subnetRequests := recorder.matching(
			http.MethodGet,
			"/v2/org/acme/nico/subnet",
		)
		require.Len(t, subnetRequests, 1)
		assert.Contains(t, subnetRequests[0].Query, "orderBy=NAME_ASC")
		assert.Contains(t, subnetRequests[0].Query, "status=Ready")
		assert.Contains(t, subnetRequests[0].Query, "siteId=site-1")
		assert.Contains(t, subnetRequests[0].Query, "vpcId=vpc-1")
		vpcPrefixListRequests := recorder.matching(
			http.MethodGet,
			"/v2/org/acme/nico/vpc-prefix",
		)
		require.Len(t, vpcPrefixListRequests, 3)
		for _, request := range vpcPrefixListRequests {
			assert.Contains(t, request.Query, "orderBy=NAME_ASC")
			assert.Contains(t, request.Query, "status=Ready")
			assert.Contains(t, request.Query, "siteId=site-1")
			assert.Contains(t, request.Query, "vpcId=vpc-2")
		}

		bmcRequests := recorder.matching(
			http.MethodPut,
			"/v2/org/acme/nico/credential/bmc",
		)
		require.Len(t, bmcRequests, 1)
		assert.JSONEq(
			t,
			fmt.Sprintf(
				`{"siteId":"site-1","kind":"SiteWideRoot","password":%q}`,
				ptyBMCPassword,
			),
			bmcRequests[0].Body,
		)

		delegationRequests := recorder.matching(
			http.MethodPut,
			"/v2/org/acme/nico/site/site-1/tenant-identity/token-delegation",
		)
		require.Len(t, delegationRequests, 1)
		assert.Contains(t, delegationRequests[0].Body, ptyDelegationClientSecret)

		var vpcQueries []string
		for _, request := range recorder.matching(http.MethodGet, "/v2/org/acme/nico/vpc") {
			vpcQueries = append(vpcQueries, request.Query)
		}
		require.NotEmpty(t, vpcQueries)
		for _, query := range vpcQueries {
			assert.Contains(t, query, "siteId=")
		}
		assert.Contains(t, strings.Join(vpcQueries, "\n"), "siteId=site-1")
		assert.Contains(t, strings.Join(vpcQueries, "\n"), "siteId=site-2")
	})

	t.Run("rack operations use the row accepted in the editor", func(t *testing.T) {
		recorder := &cliRegressionRecorder{}
		server := httptest.NewServer(newInteractiveRegressionHandler(recorder))
		defer server.Close()

		command := exec.Command(binaryPath, "--config", writeRegressionConfig(t, server.URL), "tui")
		command.Env = regressionEnvironment(map[string]string{"NICO_TOKEN": ptyAuthToken, "TERM": "xterm-256color"})
		terminal := startRegressionPTY(t, command)
		defer terminal.close()
		terminal.waitFor(t, "Type a command or")

		// The inventory name moves to a new ID while the first command is
		// cancelled. The next command must fetch the other site's racks again.
		terminal.send(t, "scope site site-two\r")
		terminal.waitFor(t, "Scope set: site =")
		terminal.send(t, "rack firmware-state get --site-id=site-1 Disp")
		terminal.waitFor(t, `rack firmware-state get --site-id=site-1 "Display Rack"`)
		terminal.sendBytes(t, []byte{KeyCtrlC})

		// Spell the site flag differently so only the new menu can satisfy
		// the wait. A space after Tab submits the newly selected rack.
		terminal.send(t, "rack firmware-state get --site-id site-1 Disp")
		terminal.waitFor(t, `rack firmware-state get --site-id site-1 "Display Rack"`)
		terminal.send(t, "\t \r")
		terminal.waitFor(t, "firmware-for-selected-rack")

		// Highlight the second row with Up, accept it with Enter, then add the
		// source operand. Both the selected ID and the added source reach DELETE.
		terminal.send(t, "scope site site-two\r")
		terminal.waitFor(t, "Scope set: site =")
		terminal.send(t, "rack health-report delete --site-id=site-1 ")
		terminal.waitFor(t, `rack health-report delete --site-id=site-1 "Display Rack"`)
		terminal.send(t, "\x1b[A\r thermal\r")
		terminal.waitFor(t, "Run rack health-report delete (DELETE)?")
		require.Empty(t, recorder.matching(http.MethodDelete, "/v2/org/acme/nico/rack/retained/health-report/thermal"))
		terminal.send(t, "y\r")
		terminal.waitFor(t, "nico:acme")

		// Editing the rack name itself clears the selection, so this read
		// uses the operator's new external ID.
		terminal.send(t, "rack firmware-state get Disp")
		terminal.waitFor(t, `rack firmware-state get "Display Rack"`)
		terminal.send(t, "\t\x7f east\"\r")
		terminal.waitFor(t, "firmware-for-edited-rack")
		terminal.send(t, "exit\r")
		terminal.waitForExit(t)

		var rackRequests []string
		for _, request := range recorder.snapshot() {
			if strings.HasPrefix(request.Path, "/v2/org/acme/nico/rack") {
				rackRequests = append(rackRequests, request.Method+" "+request.Path+"?"+request.Query)
			}
		}
		// Before the explicit site flag is typed, completion legitimately lists
		// the active site. Once the site is supplied, edits must reuse its list.
		const list = "GET /v2/org/acme/nico/rack?pageNumber=1&pageSize=100&siteId="
		assert.Equal(t, []string{
			list + "site-2", list + "site-1", list + "site-1", "GET /v2/org/acme/nico/rack/chosen/firmware?siteId=site-1",
			list + "site-2", list + "site-1", "DELETE /v2/org/acme/nico/rack/retained/health-report/thermal?siteId=site-1",
			list + "site-1", "GET /v2/org/acme/nico/rack/Display Rack east/firmware?siteId=site-1",
		}, rackRequests)
	})

	t.Run("rack firmware lookup distinguishes an ID from another rack's name", func(t *testing.T) {
		recorder := &cliRegressionRecorder{}
		server := httptest.NewServer(newInteractiveRegressionHandler(recorder))
		defer server.Close()

		command := exec.Command(binaryPath, "--config", writeRegressionConfig(t, server.URL), "tui")
		command.Env = regressionEnvironment(map[string]string{"NICO_TOKEN": ptyAuthToken, "TERM": "xterm-256color"})
		terminal := startRegressionPTY(t, command)
		defer terminal.close()
		terminal.waitFor(t, "Type a command or")
		terminal.send(t, "scope site site-two\r")
		terminal.waitFor(t, "Scope set: site =")

		for _, test := range []struct {
			input    string
			namedIDs []string
			keys     string
			result   string
		}{
			// Even one matching name needs a choice: the typed value might be an unlisted ID.
			{"Lab Rack", []string{"rack-b"}, "\x1b[B\r", `"id": "rack-b"`},
			// The literal ID remains usable when two addressable racks also share that name.
			{"Shared Rack", []string{"rack-c", "rack-d"}, "\r", `"id": "Shared Rack"`},
			// Pick the second namesake by its external ID.
			{"Shared Rack", []string{"rack-c", "rack-d"}, "rack-d\r", `"id": "rack-d"`},
			// Ctrl+D cancels before requesting firmware from any rack.
			{"Shared Rack", []string{"rack-c", "rack-d"}, "\x04", "selection cancelled"},
		} {
			terminal.send(t, fmt.Sprintf("rack firmware-state get %q\r", test.input))
			terminal.waitFor(t, fmt.Sprintf("Use rack ID %q", test.input))
			for _, id := range test.namedIDs {
				terminal.waitFor(t, fmt.Sprintf("Use rack named %q (ID %q)", test.input, id))
			}
			terminal.send(t, test.keys)
			terminal.waitFor(t, test.result)
		}
		terminal.send(t, "exit\r")
		terminal.waitForExit(t)

		var firmwarePaths []string
		for _, request := range recorder.snapshot() {
			if strings.HasSuffix(request.Path, "/firmware") {
				assert.Equal(t, http.MethodGet, request.Method)
				assert.Equal(t, "siteId=site-2", request.Query)
				firmwarePaths = append(firmwarePaths, request.Path)
			}
		}
		assert.Equal(t, []string{
			"/v2/org/acme/nico/rack/rack-b/firmware",
			"/v2/org/acme/nico/rack/Shared Rack/firmware",
			"/v2/org/acme/nico/rack/rack-d/firmware",
		}, firmwarePaths)
	})

	t.Run("interactive Allocation creation uses the selected IPv6 family", func(t *testing.T) {
		recorder := &cliRegressionRecorder{}
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, request *http.Request) {
			body, err := io.ReadAll(request.Body)
			if err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			recorder.append(cliRegressionRequest{Method: request.Method, Path: request.URL.Path, Query: request.URL.RawQuery, Body: string(body)})
			w.Header().Set("Content-Type", "application/json")
			switch request.Method + " " + request.URL.Path {
			case "GET /v2/org/acme/nico/site":
				_, _ = io.WriteString(w, `[{"id":"site-1","name":"site-one","status":"Ready"}]`)
			case "GET /v2/org/acme/nico/infrastructure-provider/current":
				_, _ = io.WriteString(w, `{"id":"provider-1"}`)
			case "GET /v2/org/acme/nico/tenant/current":
				_, _ = io.WriteString(w, `{"id":"tenant-1"}`)
			case "GET /v2/org/acme/nico/tenant/account":
				_, _ = io.WriteString(w, `[]`)
			case "GET /v2/org/acme/nico/ipblock":
				_, _ = io.WriteString(w, `[{"id":"private-root","name":"private-root","siteId":"site-1","tenantId":"tenant-1","managed":false,"status":"Ready","protocolVersion":"IPv4"},{"id":"ipv6-block","name":"provider-ipv6","siteId":"site-1","infrastructureProviderId":"provider-1","tenantId":null,"status":"Ready","prefix":"2001:db8::","prefixLength":48,"protocolVersion":"IPv6"}]`)
			case "GET /v2/org/acme/nico/ipblock/private-root":
				_, _ = io.WriteString(w, `{"id":"private-root","name":"private-root","prefix":"10.21.0.0","managed":false}`)
			case "POST /v2/org/acme/nico/allocation":
				w.WriteHeader(http.StatusCreated)
				_, _ = io.WriteString(w, `{"id":"allocation-1","name":"ipv6-allocation"}`)
			default:
				http.NotFound(w, request)
			}
		}))
		defer server.Close()

		configPath := writeRegressionConfig(t, server.URL)
		command := exec.Command(binaryPath, "--config", configPath, "tui")
		command.Env = regressionEnvironment(map[string]string{"NICO_TOKEN": ptyAuthToken, "TERM": "xterm-256color"})
		terminal := startRegressionPTY(t, command)
		defer terminal.close()

		terminal.waitFor(t, "Type a command or")
		terminal.send(t, "allocation create\r")
		terminal.waitFor(t, "Allocation name")
		terminal.send(t, "ipv6-allocation\r")
		terminal.waitFor(t, "Description (optional)")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Tenant:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Resource type:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Constraint type:")
		terminal.send(t, "\r")
		terminal.waitFor(t, "Constraint value (prefix length, e.g. 56)")
		terminal.send(t, "64\r")
		terminal.waitFor(t, "Allocation created: ipv6-allocation")
		terminal.send(t, "ip-block get private-root\r")
		terminal.waitFor(t, "10.21.0.0")
		terminal.send(t, "exit\r")
		terminal.waitForExit(t)

		requests := recorder.matching(http.MethodPost, "/v2/org/acme/nico/allocation")
		require.Len(t, requests, 1)
		assert.JSONEq(t, `{"name":"ipv6-allocation","siteId":"site-1","tenantId":"tenant-1","allocationConstraints":[{"resourceType":"IPBlock","resourceTypeId":"ipv6-block","constraintType":"Reserved","constraintValue":64}]}`, requests[0].Body)
		ipBlockRequests := recorder.matching(http.MethodGet, "/v2/org/acme/nico/ipblock")
		require.Len(t, ipBlockRequests, 2)
		assert.Contains(t, ipBlockRequests[0].Query, "siteId=site-1")
		assert.Contains(t, ipBlockRequests[0].Query, "infrastructureProviderId=provider-1")
		assert.NotContains(t, ipBlockRequests[1].Query, "siteId=", "management lookup restores the original scope")
		require.Len(t, recorder.matching(http.MethodGet, "/v2/org/acme/nico/ipblock/private-root"), 1, "private roots remain selectable for management")
		for _, request := range recorder.snapshot() {
			assert.NotEqual(t, "/v2/org/acme/nico/ipblock/ipv6-block", request.Path, "the picker already provides the protocol version")
		}
	})

	t.Run("interactive Ctrl+D prints goodbye", func(t *testing.T) {
		configPath := writeRegressionConfig(t, "http://127.0.0.1:1")
		command := exec.Command(binaryPath, "--config", configPath, "tui")
		command.Env = regressionEnvironment(map[string]string{
			"NICO_TOKEN": ptyAuthToken,
			"TERM":       "xterm-256color",
		})

		terminal := startRegressionPTY(t, command)
		defer terminal.close()

		terminal.waitFor(t, "NICo Interactive Mode")
		terminal.waitFor(t, "Type a command or")
		terminal.waitFor(t, "nico:acme")
		terminal.sendBytes(t, []byte{KeyCtrlD})
		terminal.waitFor(t, "Goodbye.")
		terminal.waitForExit(t)
	})

	t.Run("non-interactive generated command keeps shared debug output redacted", func(t *testing.T) {
		recorder := &cliRegressionRecorder{}
		server := httptest.NewServer(newInteractiveRegressionHandler(recorder))
		defer server.Close()

		configPath := writeRegressionConfig(t, server.URL)
		body := fmt.Sprintf(
			`{"siteId":"site-1","kind":"SiteWideRoot","password":%q}`,
			nonInteractiveBMCPassword,
		)
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		command := exec.CommandContext(
			ctx,
			binaryPath,
			"--config", configPath,
			"--debug",
			"bmc-credential", "create",
			"--data", body,
		)
		command.Env = regressionEnvironment(map[string]string{
			"NICO_TOKEN": ptyAuthToken,
		})
		output, err := command.CombinedOutput()
		require.NoError(t, err, "non-interactive command output:\n%s", sanitizeRegressionOutput(string(output)))

		text := string(output)
		assert.NotContains(t, text, ptyAuthToken)
		assert.NotContains(t, text, nonInteractiveBMCPassword)
		assert.Contains(t, text, "NICO_TOKEN")
		assert.Contains(t, text, "REDACTED")
		assert.Contains(t, text, "Request body:")
		assert.Contains(t, text, "<redacted>")
		assert.Contains(t, text, `"id": "credential-noninteractive"`)

		requests := recorder.matching(
			http.MethodPut,
			"/v2/org/acme/nico/credential/bmc",
		)
		require.Len(t, requests, 1)
		assert.Contains(t, requests[0].Body, nonInteractiveBMCPassword)
		assert.Equal(t, "Bearer "+ptyAuthToken, requests[0].Authorization)
	})
}

func TestCLIRegression_OSCreateRegisteredSites(t *testing.T) {
	binaryPath := buildRegressionCLI(t)
	for _, osType := range []string{operatingSystemTypeImage, operatingSystemTypeTemplatedIPXE} {
		t.Run(osType, func(t *testing.T) {
			const selectedSiteID = "497f6eca-6276-4993-bfeb-53cbbbba6f08"
			recorder := &cliRegressionRecorder{}
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, request *http.Request) {
				body, err := io.ReadAll(request.Body)
				require.NoError(t, err)
				recorder.append(cliRegressionRequest{
					Method: request.Method,
					Path:   request.URL.Path,
					Body:   string(body),
				})
				w.Header().Set("Content-Type", "application/json")
				switch request.URL.Path {
				case "/v2/org/acme/nico/tenant/current":
					_, _ = io.WriteString(w, `{"id":"tenant-1"}`)
				case "/v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[
						{"id":"pending-site","name":"pending-site","status":"Pending"},
						{"id":"other-site","name":"registered-one","status":"Registered"},
						{"id":"`+selectedSiteID+`","name":"registered-two","status":"Registered"}
					]`)
				case "/v2/org/acme/nico/ipxe-template":
					assert.Equal(t, selectedSiteID, request.URL.Query().Get("siteId"))
					_, _ = io.WriteString(w, `[{"id":"template-1","name":"Ubuntu Template"}]`)
				case "/v2/org/acme/nico/operating-system":
					assert.Equal(t, http.MethodPost, request.Method)
					w.WriteHeader(http.StatusCreated)
					_, _ = io.WriteString(w, `{"id":"os-1","name":"registered-site-os"}`)
				default:
					http.NotFound(w, request)
				}
			}))
			defer server.Close()
			command := exec.Command(binaryPath, "--config", writeRegressionConfig(t, server.URL), "tui")
			command.Env = regressionEnvironment(map[string]string{
				"NICO_TOKEN": ptyAuthToken,
				"TERM":       "xterm-256color",
			})
			terminal := startRegressionPTY(t, command)
			defer terminal.close()
			terminal.waitFor(t, "Type a command or")
			terminal.send(t, "operating-system create\r")
			terminal.waitFor(t, "Operating system name")
			terminal.send(t, "registered-site-os\r")
			terminal.waitFor(t, "Description (optional)")
			terminal.send(t, "\r")
			terminal.waitFor(t, "Operating system type")
			terminal.send(t, osType+"\r")
			terminal.waitFor(t, "registered-two")
			assert.Contains(t, terminal.transcript(), "registered-one")
			assert.NotContains(t, terminal.transcript(), "pending-site")
			terminal.send(t, "registered-two\r")
			if osType == operatingSystemTypeImage {
				terminal.waitFor(t, "Image URL")
				terminal.send(t, "https://example.com/os.qcow2\r")
				terminal.waitFor(t, "Image SHA")
				terminal.send(t, strings.Repeat("a", 64)+"\r")
				terminal.waitFor(t, "Specify root filesystem by")
				terminal.send(t, rootFilesystemTypeLabel+"\r")
				terminal.waitFor(t, "Root filesystem label")
				terminal.send(t, "rootfs\r")
				terminal.waitFor(t, "Image authentication type")
				terminal.send(t, authTypeNone+"\r")
				terminal.waitFor(t, "Image disk (optional)")
				terminal.send(t, "\r")
			}
			terminal.waitFor(t, "User data (optional)")
			terminal.send(t, "\r")
			terminal.waitFor(t, "Allow override at instance creation?")
			terminal.send(t, "n\r")
			terminal.waitFor(t, "Enable phone home?")
			terminal.send(t, "n\r")
			terminal.waitFor(t, "Operating system created: registered-site-os (os-1)")
			requests := recorder.matching(http.MethodPost, "/v2/org/acme/nico/operating-system")
			require.Len(t, requests, 1)
			var createdBody map[string]interface{}
			require.NoError(t, json.Unmarshal([]byte(requests[0].Body), &createdBody))
			assert.Equal(t, []interface{}{selectedSiteID}, createdBody["siteIds"])
			terminal.send(t, "exit\r")
			terminal.waitForExit(t)
		})
	}
}

func TestCLIRegression_RegisteredSiteSelection(t *testing.T) {
	binaryPath := buildRegressionCLI(t)
	for _, commandName := range []string{"vpc create", "ssh-key-group create", "expected-switch create"} {
		t.Run(commandName, func(t *testing.T) {
			recorder := &cliRegressionRecorder{}
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, request *http.Request) {
				body, err := io.ReadAll(request.Body)
				require.NoError(t, err)
				recorder.append(cliRegressionRequest{
					Method: request.Method,
					Path:   request.URL.Path,
					Body:   string(body),
				})
				w.Header().Set("Content-Type", "application/json")
				switch request.Method + " " + request.URL.Path {
				case "GET /v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[{"id":"pending","name":"pending","status":"Pending"},{"id":"registered-one","name":"registered-one","status":"Registered"},{"id":"registered-two","name":"registered-two","status":"Registered"}]`)
				case "GET /v2/org/acme/nico/sshkey":
					_, _ = io.WriteString(w, `[]`)
				case "POST /v2/org/acme/nico/vpc", "POST /v2/org/acme/nico/sshkeygroup", "POST /v2/org/acme/nico/expected-switch":
					w.WriteHeader(http.StatusCreated)
					_, _ = io.WriteString(w, `{"id":"created","name":"registered-resource"}`)
				default:
					http.NotFound(w, request)
				}
			}))
			defer server.Close()
			command := exec.Command(binaryPath, "--config", writeRegressionConfig(t, server.URL), "tui")
			command.Env = regressionEnvironment(map[string]string{
				"NICO_TOKEN": ptyAuthToken,
				"TERM":       "xterm-256color",
			})
			terminal := startRegressionPTY(t, command)
			defer terminal.close()
			terminal.waitFor(t, "Type a command or")
			if commandName == "expected-switch create" {
				terminal.send(t, `expected-switch create --data '{"siteId":"pending"}'`+"\r")
				terminal.waitFor(t, `site "pending" is unavailable or not in Registered state`)
				assert.Empty(t, recorder.matching(http.MethodPost, "/v2/org/acme/nico/expected-switch"))
				terminal.send(t, `expected-switch create --data '{"siteId":"registered-two"}'`+"\r")
				terminal.waitFor(t, "Run expected-switch create (POST)?")
				terminal.send(t, "y\r")
				terminal.waitFor(t, `"id": "created"`)
			} else {
				terminal.send(t, commandName+"\r")
				if commandName == "ssh-key-group create" {
					terminal.waitFor(t, "SSH key group name")
					terminal.send(t, "registered-resource\r")
					terminal.waitFor(t, "Description (optional)")
					terminal.send(t, "\r")
					terminal.waitFor(t, "Add site?")
					terminal.send(t, "y\r")
				}
				terminal.waitFor(t, "registered-two")
				assert.NotContains(t, terminal.transcript(), "pending")
				terminal.send(t, "registered-two\r")
				if commandName == "vpc create" {
					terminal.waitFor(t, "VPC name")
					terminal.send(t, "registered-resource\r")
					terminal.waitFor(t, "Description (optional)")
					terminal.send(t, "\r")
					terminal.waitFor(t, "VPC created: registered-resource")
				} else {
					terminal.waitFor(t, "Add another site (have 1)?")
					terminal.send(t, "n\r")
					terminal.waitFor(t, "SSH key group created: registered-resource")
				}
			}
			path := "/v2/org/acme/nico/expected-switch"
			switch commandName {
			case "vpc create":
				path = "/v2/org/acme/nico/vpc"
			case "ssh-key-group create":
				path = "/v2/org/acme/nico/sshkeygroup"
			}
			requests := recorder.matching(http.MethodPost, path)
			require.Len(t, requests, 1)
			var body map[string]interface{}
			require.NoError(t, json.Unmarshal([]byte(requests[0].Body), &body))
			if commandName == "ssh-key-group create" {
				assert.Equal(t, []interface{}{"registered-two"}, body["siteIds"])
			} else {
				assert.Equal(t, "registered-two", body["siteId"])
			}
			terminal.send(t, "exit\r")
			terminal.waitForExit(t)
		})
	}
}

func TestCLIRegression_SSHKeyGroupUpdateSiteSelection(t *testing.T) {
	binaryPath := buildRegressionCLI(t)
	const existingSiteID = "497f6eca-6276-4993-bfeb-53cbbbba6f08"
	const registeredSiteID = "3b78c28b-c734-48fd-84f4-2731ee6ce19e"
	for _, test := range []struct {
		name           string
		retainExisting bool
		wantIDs        []interface{}
	}{
		{
			name:           "retain pending association and add registered site",
			retainExisting: true,
			wantIDs:        []interface{}{existingSiteID, registeredSiteID},
		},
		{
			name:    "replace existing association",
			wantIDs: []interface{}{registeredSiteID},
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			recorder := &cliRegressionRecorder{}
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, request *http.Request) {
				body, err := io.ReadAll(request.Body)
				require.NoError(t, err)
				recorder.append(cliRegressionRequest{
					Method: request.Method,
					Path:   request.URL.Path,
					Body:   string(body),
				})
				w.Header().Set("Content-Type", "application/json")
				switch request.Method + " " + request.URL.Path {
				case "GET /v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[
						{"id":"pending","name":"new-pending","status":"Pending"},
						{"id":"registered-one","name":"registered-one","status":"Registered"},
						{"id":"`+registeredSiteID+`","name":"registered-two","status":"Registered"}
					]`)
				case "GET /v2/org/acme/nico/sshkeygroup":
					_, _ = io.WriteString(w, `[{"id":"group-1","name":"group-one","version":"version-1",
						"siteAssociations":[{"site":{"id":"`+existingSiteID+`","name":"existing-pending","status":"Pending"}}]}]`)
				case "PATCH /v2/org/acme/nico/sshkeygroup/group-1":
					_, _ = io.WriteString(w, `{"id":"group-1","name":"group-one"}`)
				default:
					http.NotFound(w, request)
				}
			}))
			defer server.Close()
			command := exec.Command(binaryPath, "--config", writeRegressionConfig(t, server.URL), "tui")
			command.Env = regressionEnvironment(map[string]string{
				"NICO_TOKEN": ptyAuthToken,
				"TERM":       "xterm-256color",
			})
			terminal := startRegressionPTY(t, command)
			defer terminal.close()
			terminal.waitFor(t, "Type a command or")
			terminal.send(t, "ssh-key-group update\r")
			terminal.waitFor(t, "SSH key group name (optional)")
			terminal.send(t, "\r")
			terminal.waitFor(t, "Description (optional)")
			terminal.send(t, "\r")
			terminal.waitFor(t, "Replace associated sites (select none to clear)?")
			terminal.send(t, "y\r")
			terminal.waitFor(t, "Add site?")
			terminal.send(t, "y\r")
			terminal.waitFor(t, "existing-pending")
			assert.Contains(t, terminal.transcript(), "registered-two")
			assert.NotContains(t, terminal.transcript(), "new-pending")
			assert.NotContains(t, terminal.transcript(), "Replace site IDs")
			if test.retainExisting {
				terminal.send(t, "existing-pending\r")
				terminal.waitFor(t, "Add another site (have 1)?")
				terminal.send(t, "y\r")
				terminal.waitFor(t, "site:")
			}
			terminal.send(t, "REGISTERED-TWO\r")
			if test.retainExisting {
				terminal.waitFor(t, "Add another site (have 2)?")
			} else {
				terminal.waitFor(t, "Add another site (have 1)?")
			}
			terminal.send(t, "n\r")
			terminal.waitFor(t, "Replace SSH key IDs")
			terminal.send(t, "\r")
			terminal.waitFor(t, "SSH key group updated: group-one")
			requests := recorder.matching(http.MethodPatch, "/v2/org/acme/nico/sshkeygroup/group-1")
			require.Len(t, requests, 1)
			var body map[string]interface{}
			require.NoError(t, json.Unmarshal([]byte(requests[0].Body), &body))
			assert.Equal(t, test.wantIDs, body["siteIds"])
			assert.Equal(t, "version-1", body["version"])
			terminal.send(t, "exit\r")
			terminal.waitForExit(t)
		})
	}
}

func buildRegressionCLI(t *testing.T) string {
	t.Helper()
	binaryPath := filepath.Join(t.TempDir(), "nicocli")
	command := exec.Command("go", "build", "-o", binaryPath, "../cmd/cli")
	output, err := command.CombinedOutput()
	require.NoError(t, err, "building nicocli:\n%s", output)
	return binaryPath
}

func writeRegressionConfig(t *testing.T, baseURL string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "config.yaml")
	contents := fmt.Sprintf(
		"api:\n  base: %s\n  org: acme\n  name: nico\nauth:\n  token: %s\n",
		baseURL,
		ptyAuthToken,
	)
	require.NoError(t, os.WriteFile(path, []byte(contents), 0600))
	return path
}

func regressionEnvironment(overrides map[string]string) []string {
	values := make(map[string]string, len(overrides))
	for key, value := range overrides {
		values[key] = value
	}
	var environment []string
	for _, entry := range os.Environ() {
		key, _, _ := strings.Cut(entry, "=")
		if strings.HasPrefix(key, "NICO_") {
			continue
		}
		if _, replaced := values[key]; replaced {
			continue
		}
		environment = append(environment, entry)
	}
	for key, value := range values {
		environment = append(environment, key+"="+value)
	}
	return environment
}

func newInteractiveRegressionHandler(recorder *cliRegressionRecorder) http.Handler {
	var rackLists atomic.Int32
	return http.HandlerFunc(func(w http.ResponseWriter, request *http.Request) {
		body, _ := io.ReadAll(request.Body)
		recorder.append(cliRegressionRequest{
			Method:        request.Method,
			Path:          request.URL.Path,
			Query:         request.URL.RawQuery,
			Authorization: request.Header.Get("Authorization"),
			Accept:        request.Header.Get("Accept"),
			ContentType:   request.Header.Get("Content-Type"),
			Body:          string(body),
		})
		w.Header().Set("Content-Type", "application/json")

		switch {
		case request.Method == http.MethodGet && request.URL.Path == "/v2/org/acme/nico/rack" && request.URL.Query().Get("siteId") == "site-2":
			// Legacy rows have no external ID, and two addressable racks can share a name.
			_, _ = io.WriteString(w, `[{"name":"Lab Rack"},{"id":"rack-b","name":"Lab Rack"},
				{"id":"rack-c","name":"Shared Rack"},{"id":"rack-d","name":"Shared Rack"}]`)
		case request.Method == http.MethodGet && request.URL.Path == "/v2/org/acme/nico/rack/Shared Rack/firmware":
			// This rack can be read by ID before it appears in the list.
			_, _ = io.WriteString(w, `{"id":"Shared Rack","components":[]}`)
		case request.Method == http.MethodGet && request.URL.Path == "/v2/org/acme/nico/rack/rack-b/firmware":
			_, _ = io.WriteString(w, `{"id":"rack-b","components":[]}`)
		case request.Method == http.MethodGet && request.URL.Path == "/v2/org/acme/nico/rack/rack-d/firmware":
			_, _ = io.WriteString(w, `{"id":"rack-d","components":[]}`)
		case request.Method == http.MethodGet && request.URL.Path == "/v2/org/acme/nico/rack":
			if request.URL.Query().Get("siteId") != "site-1" {
				_, _ = io.WriteString(w, `[]`)
			} else {
				switch rackLists.Add(1) {
				case 1:
					_, _ = io.WriteString(w, `[{"name":"Display Rack","id":"before-clear"}]`)
				case 2:
					_, _ = io.WriteString(w, `[{"name":"Display Rack","id":"chosen"}]`)
				case 3:
					_, _ = io.WriteString(w, `[{"name":"First Rack","id":"other"},{"name":"Display Rack","id":"retained"}]`)
				default:
					_, _ = io.WriteString(w, `[{"name":"Display Rack","id":"different"}]`)
				}
			}
		case request.Method == http.MethodGet && request.URL.Path == "/v2/org/acme/nico/rack/chosen/firmware" && request.URL.Query().Get("siteId") == "site-1":
			_, _ = io.WriteString(w, `{"id":"firmware-for-selected-rack","components":[]}`)
		case request.Method == http.MethodGet && request.URL.Path == "/v2/org/acme/nico/rack/Display Rack east/firmware":
			_, _ = io.WriteString(w, `{"id":"firmware-for-edited-rack","components":[]}`)
		case request.Method == http.MethodDelete && request.URL.Path == "/v2/org/acme/nico/rack/retained/health-report/thermal":
			w.WriteHeader(http.StatusNoContent)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/site":
			_, _ = io.WriteString(w, `[
				{"id":"site-1","name":"site-one","status":"Registered"},
				{"id":"site-2","name":"site-two","status":"Registered"}
			]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/site/site-1":
			_, _ = io.WriteString(w, `{
				"id":"site-1",
				"name":"site-one",
				"status":"Ready",
				"infrastructureProviderId":"provider-1"
			}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/site/site-2":
			_, _ = io.WriteString(w, `{
				"id":"site-2",
				"name":"site-two",
				"status":"Ready",
				"infrastructureProviderId":"provider-1"
			}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/vpc":
			_, _ = io.WriteString(w, `[
				{"id":"vpc-1","name":"vpc-one","siteId":"site-1","status":"Ready","networkVirtualizationType":"ETHERNET_VIRTUALIZER"},
				{"id":"vpc-2","name":"vpc-two","siteId":"site-1","status":"Ready","networkVirtualizationType":"FNN","slaacEnabled":true},
				{"id":"vpc-flat","name":"flat-vpc","siteId":"site-1","status":"Ready","networkVirtualizationType":"FLAT"},
				{"id":"vpc-allocated","name":"allocated-vpc","siteId":"site-2","status":"Ready","networkVirtualizationType":"ETHERNET_VIRTUALIZER"}
			]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/subnet":
			if request.URL.Query().Get("status") == "Ready" {
				_, _ = io.WriteString(w, `[
					{"id":"subnet-1","name":"tenant-subnet","siteId":"site-1","vpcId":"vpc-1","status":"Ready"},
					{"id":"subnet-2","name":"tenant-subnet-two","siteId":"site-1","vpcId":"vpc-1","status":"Ready"}
				]`)
				return
			}
			_, _ = io.WriteString(w, `[
				{"id":"subnet-pending","name":"pending-subnet","siteId":"site-1","vpcId":"vpc-1","status":"Pending"},
				{"id":"subnet-1","name":"tenant-subnet","siteId":"site-1","vpcId":"vpc-1","status":"Ready"},
				{"id":"subnet-2","name":"tenant-subnet-two","siteId":"site-1","vpcId":"vpc-1","status":"Ready"}
			]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/operating-system":
			// The final flat-VPC instance has no registered OS to select.
			if len(recorder.matching(http.MethodPost, "/v2/org/acme/nico/instance")) == 3 {
				_, _ = io.WriteString(w, `[]`)
				return
			}
			_, _ = io.WriteString(w, `[{"id":"os-1","name":"existing-os"}]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/sshkeygroup":
			_, _ = io.WriteString(w, `[]`)
		case request.Method == http.MethodPost &&
			request.URL.Path == "/v2/org/acme/nico/instance":
			instanceRequest := map[string]interface{}{}
			_ = json.Unmarshal(body, &instanceRequest)
			w.WriteHeader(http.StatusCreated)
			_, _ = fmt.Fprintf(
				w,
				`{"id":"instance-1","name":%q,"status":"Pending"}`,
				str(instanceRequest, "name"),
			)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/infrastructure-provider/current":
			w.WriteHeader(http.StatusForbidden)
			_, _ = io.WriteString(w, `{"message":"not a provider"}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/tenant/current":
			_, _ = io.WriteString(w, `{"id":"tenant-1"}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/tenant/account":
			_, _ = io.WriteString(w, `[{
				"id":"tenant-account-1",
				"tenantId":"tenant-1",
				"infrastructureProviderId":"provider-1",
				"status":"Ready",
				"siteCapabilities":[
					{"targetedInstanceCreation":false},
					{"siteIds":["site-1"],"targetedInstanceCreation":true}
				]
			}]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/ipblock":
			_, _ = io.WriteString(w, `[
				{"id":"provider-ready-id","name":"provider-ready","siteId":"site-1","status":"Ready","tenantId":null,"protocolVersion":"IPv4"},
				{"id":"tenant-pending-id","name":"tenant-pending","siteId":"site-1","status":"Pending","tenantId":"tenant-1","protocolVersion":"IPv4"},
				{"id":"tenant-ready-id","name":"tenant-ready","siteId":"site-1","status":"Ready","tenantId":"tenant-1","protocolVersion":"IPv4"},
				{"id":"tenant-ready-v6-id","name":"tenant-ready-v6","siteId":"site-1","status":"Ready","tenantId":"tenant-1","protocolVersion":"IPv6"}
			]`)
		case request.Method == http.MethodPost &&
			request.URL.Path == "/v2/org/acme/nico/subnet":
			w.WriteHeader(http.StatusCreated)
			_, _ = io.WriteString(w, `{"id":"subnet-created","name":"tenant-subnet-created","status":"Pending"}`)
		case request.Method == http.MethodPost &&
			request.URL.Path == "/v2/org/acme/nico/vpc-prefix":
			w.WriteHeader(http.StatusCreated)
			_, _ = io.WriteString(w, `{"id":"prefix-1","name":"tenant-ipv6-prefix","status":"Pending"}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/vpc-prefix":
			if request.URL.Query().Get("status") == "Ready" {
				readyRequestCount := len(recorder.matching(
					http.MethodGet,
					"/v2/org/acme/nico/vpc-prefix",
				))
				if readyRequestCount == 1 {
					_, _ = io.WriteString(w, `[]`)
					return
				}
				_, _ = io.WriteString(w, `[
					{"id":"vpc-prefix-1","name":"ready-prefix-one","vpcId":"vpc-2","status":"Ready"},
					{"id":"vpc-prefix-2","name":"ready-prefix-two","vpcId":"vpc-2","status":"Ready"},
					{"id":"vpc-prefix-3","name":"ready-prefix-three","vpcId":"vpc-2","status":"Ready"},
					{"id":"vpc-prefix-4","name":"ready-prefix-four","vpcId":"vpc-2","status":"Ready"}
				]`)
				return
			}
			_, _ = io.WriteString(w, `[
				{"id":"vpc-prefix-pending","name":"pending-prefix","vpcId":"vpc-2","status":"Pending"},
				{"id":"vpc-prefix-1","name":"ready-prefix-one","vpcId":"vpc-2","status":"Ready"},
				{"id":"vpc-prefix-2","name":"ready-prefix-two","vpcId":"vpc-2","status":"Ready"},
				{"id":"vpc-prefix-3","name":"ready-prefix-three","vpcId":"vpc-2","status":"Ready"},
				{"id":"vpc-prefix-4","name":"ready-prefix-four","vpcId":"vpc-2","status":"Ready"}
			]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/machine":
			_, _ = io.WriteString(w, `[
				{
					"id":"machine-1",
					"labels":{"hostname":"host-one"},
					"siteId":"site-1",
					"status":"Ready"
				}
			]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/machine/machine-1":
			machineDetailRequestCount := len(recorder.matching(
				http.MethodGet,
				"/v2/org/acme/nico/machine/machine-1",
			))
			if machineDetailRequestCount == 2 {
				_, _ = io.WriteString(w, `{
					"id":"machine-1",
					"siteId":"site-1",
					"status":"Ready",
					"machineCapabilities":[
						{"type":"InfiniBand","name":"ConnectX-7","count":3,"inactiveDevices":[1]}
					]
				}`)
				return
			}
			if machineDetailRequestCount == 3 {
				_, _ = io.WriteString(w, `{
					"id":"machine-1",
					"siteId":"site-1",
					"status":"Ready",
					"machineCapabilities":[
						{"type":"Network","name":"dual-dpu-network","deviceType":"DPU","count":2}
					]
				}`)
				return
			}
			_, _ = io.WriteString(w, `{
				"id":"machine-1",
				"siteId":"site-1",
				"status":"Ready",
				"machineCapabilities":[]
			}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/infiniband-partition":
			_, _ = io.WriteString(w, `[
				{"id":"ib-partition-1","name":"training-partition","siteId":"site-1","status":"Ready"},
				{"id":"ib-partition-2","name":"storage-partition","siteId":"site-1","status":"Ready"}
			]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/machine/machine-1/status-history":
			w.WriteHeader(http.StatusUnprocessableEntity)
			_, _ = io.WriteString(
				w,
				`{"message":"history unavailable","data":{"field":"machineId"}}`,
			)
		case request.Method == http.MethodPatch &&
			request.URL.Path == "/v2/org/acme/nico/machine/machine-1/power":
			w.WriteHeader(http.StatusAccepted)
			_, _ = io.WriteString(w, `{"status":"accepted"}`)
		case request.Method == http.MethodDelete &&
			request.URL.Path == "/v2/org/acme/nico/machine/machine-1":
			w.WriteHeader(http.StatusAccepted)
			_, _ = io.WriteString(w, `{"message":"Deletion request was accepted"}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/dpu-extension-service":
			_, _ = io.WriteString(w, `[
				{"id":"service-1","name":"telemetry","siteId":"site-1"},
				{"id":"service-2","name":"storage","siteId":"site-1"}
			]`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/dpu-extension-service/service-1":
			_, _ = io.WriteString(
				w,
				`{"id":"service-1","name":"telemetry","version":"v2","activeVersions":["v1","v2"]}`,
			)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/dpu-extension-service/service-1/version/v1":
			_, _ = io.WriteString(
				w,
				`{"id":"service-1","name":"telemetry","version":"v1"}`,
			)
		case request.Method == http.MethodPost &&
			request.URL.Path == "/v2/org/acme/nico/vpc-peering":
			w.WriteHeader(http.StatusCreated)
			_, _ = io.WriteString(w, `{"id":"peering-1","status":"Ready"}`)
		case request.Method == http.MethodGet &&
			request.URL.Path == "/v2/org/acme/nico/vpc-peering":
			peerings := make([]map[string]string, 0)
			for i, peeringRequest := range recorder.matching(
				http.MethodPost,
				"/v2/org/acme/nico/vpc-peering",
			) {
				var peering map[string]string
				if err := json.Unmarshal([]byte(peeringRequest.Body), &peering); err != nil {
					http.Error(w, err.Error(), http.StatusInternalServerError)
					return
				}
				peerings = append(peerings, map[string]string{
					"id":     fmt.Sprintf("peering-%d", i+1),
					"siteId": peering["siteId"],
					"vpc1Id": peering["vpc1Id"],
					"vpc2Id": peering["vpc2Id"],
				})
			}
			if err := json.NewEncoder(w).Encode(peerings); err != nil {
				return
			}
		case request.Method == http.MethodPut &&
			request.URL.Path == "/v2/org/acme/nico/credential/bmc":
			w.WriteHeader(http.StatusAccepted)
			id := "credential-1"
			if bytes.Contains(body, []byte(nonInteractiveBMCPassword)) {
				id = "credential-noninteractive"
			}
			_, _ = fmt.Fprintf(w, `{"id":%q,"siteId":"site-1","kind":"SiteWideRoot"}`, id)
		case request.Method == http.MethodPut &&
			request.URL.Path == "/v2/org/acme/nico/site/site-1/tenant-identity/token-delegation":
			_, _ = io.WriteString(
				w,
				`{"tokenEndpoint":"https://exchange.example.test/token","subjectTokenAudience":"spiffe://example.test/workload"}`,
			)
		default:
			w.WriteHeader(http.StatusNotFound)
			_ = json.NewEncoder(w).Encode(map[string]string{
				"message": fmt.Sprintf(
					"unexpected regression request: %s %s",
					request.Method,
					request.URL.RequestURI(),
				),
			})
		}
	})
}

type regressionPTY struct {
	command *exec.Cmd
	file    *os.File

	mu      sync.Mutex
	output  bytes.Buffer
	cursor  int
	readErr error
	notify  chan struct{}

	waitOnce sync.Once
	waitErr  error
}

func startRegressionPTY(t *testing.T, command *exec.Cmd) *regressionPTY {
	t.Helper()
	file, err := pty.Start(command)
	require.NoError(t, err)
	require.NoError(t, pty.Setsize(file, &pty.Winsize{Rows: 60, Cols: 180}))

	session := &regressionPTY{
		command: command,
		file:    file,
		notify:  make(chan struct{}, 1),
	}
	go session.read()
	return session
}

func (s *regressionPTY) read() {
	buffer := make([]byte, 4096)
	for {
		n, err := s.file.Read(buffer)
		s.mu.Lock()
		if n > 0 {
			_, _ = s.output.Write(buffer[:n])
		}
		if err != nil {
			s.readErr = err
		}
		s.mu.Unlock()
		select {
		case s.notify <- struct{}{}:
		default:
		}
		if err != nil {
			return
		}
	}
}

func (s *regressionPTY) send(t *testing.T, value string) {
	t.Helper()
	s.sendBytes(t, []byte(value))
}

func (s *regressionPTY) sendBytes(t *testing.T, value []byte) {
	t.Helper()
	_, err := s.file.Write(value)
	require.NoError(t, err)
}

func (s *regressionPTY) waitFor(t *testing.T, expected string) {
	t.Helper()
	timer := time.NewTimer(10 * time.Second)
	defer timer.Stop()

	for {
		s.mu.Lock()
		output := s.output.String()
		if index := strings.Index(output[s.cursor:], expected); index >= 0 {
			s.cursor += index + len(expected)
			s.mu.Unlock()
			return
		}
		readErr := s.readErr
		s.mu.Unlock()

		if readErr != nil {
			t.Fatalf(
				"terminal ended before %q appeared: %v\ntranscript:\n%s",
				expected,
				readErr,
				sanitizeRegressionOutput(output),
			)
		}
		select {
		case <-s.notify:
		case <-timer.C:
			t.Fatalf(
				"timed out waiting for %q\ntranscript:\n%s",
				expected,
				sanitizeRegressionOutput(output),
			)
		}
	}
}

func (s *regressionPTY) waitForEchoDisabled(t *testing.T) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for {
		enabled, err := regressionPTYEchoEnabled(s.file)
		require.NoError(t, err)
		if !enabled {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf(
				"terminal echo stayed enabled at a secret prompt\ntranscript:\n%s",
				sanitizeRegressionOutput(s.transcript()),
			)
		}
		time.Sleep(time.Millisecond)
	}
}

func (s *regressionPTY) transcript() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.output.String()
}

func (s *regressionPTY) waitForExit(t *testing.T) {
	t.Helper()
	done := make(chan struct{})
	go func() {
		s.wait()
		close(done)
	}()
	select {
	case <-done:
		require.NoError(t, s.waitErr)
	case <-time.After(10 * time.Second):
		t.Fatalf("nicocli did not exit\ntranscript:\n%s", sanitizeRegressionOutput(s.transcript()))
	}
}

func (s *regressionPTY) wait() {
	s.waitOnce.Do(func() {
		s.waitErr = s.command.Wait()
	})
}

func (s *regressionPTY) close() {
	_ = s.file.Close()
	if s.command.ProcessState == nil {
		_ = s.command.Process.Kill()
	}
	s.wait()
}

func sanitizeRegressionOutput(output string) string {
	for _, secret := range []string{
		ptyAuthToken,
		ptyBMCPassword,
		ptyDelegationClientSecret,
		nonInteractiveBMCPassword,
	} {
		output = strings.ReplaceAll(output, secret, "<test-secret-redacted>")
	}
	return output
}

func TestRoutingProfileDefinitionSelector_RealTerminal(t *testing.T) {
	binaryPath := buildRegressionCLI(t)
	for _, cancel := range []bool{false, true} {
		name := "select profile"
		if cancel {
			name = "cancel profile selection"
		}
		t.Run(name, func(t *testing.T) {
			recorder := &cliRegressionRecorder{}
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				recorder.append(cliRegressionRequest{Method: r.Method, Path: r.URL.Path, Query: r.URL.RawQuery})
				w.Header().Set("Content-Type", "application/json")
				switch r.URL.Path {
				case "/v2/org/acme/nico/site":
					_, _ = io.WriteString(w, `[{"id":"site-one","name":"Site One","status":"Registered"}]`)
				case "/v2/org/acme/nico/site/routing-profile":
					assert.Equal(t, "site-one", r.URL.Query().Get("siteId"))
					_, _ = io.WriteString(w, `[{"name":"EXTERNAL","config":{}},{"name":"tenant-edge","config":{}}]`)
				case "/v2/org/acme/nico/site/routing-profile/tenant-edge":
					assert.Equal(t, "site-one", r.URL.Query().Get("siteId"))
					_, _ = io.WriteString(w, `{"name":"tenant-edge","config":{"accessTier":3}}`)
				default:
					_, _ = io.WriteString(w, `{}`)
				}
			}))
			defer server.Close()
			command := exec.Command(binaryPath, "--config", writeRegressionConfig(t, server.URL), "tui")
			command.Env = regressionEnvironment(map[string]string{"NICO_TOKEN": ptyAuthToken, "TERM": "xterm-256color"})
			terminal := startRegressionPTY(t, command)
			defer terminal.close()
			terminal.waitFor(t, "Type a command or")
			terminal.send(t, "site routing-profile-definition get\r")
			terminal.waitFor(t, "tenant-edge")
			if cancel {
				terminal.sendBytes(t, []byte{KeyEscape})
				terminal.waitFor(t, "selection cancelled")
			} else {
				terminal.send(t, "tenant-edge\r")
				terminal.waitFor(t, `"accessTier": 3`)
			}
			terminal.send(t, "scope\r")
			terminal.waitFor(t, "Site One")
			terminal.send(t, "exit\r")
			terminal.waitForExit(t)
			gets := recorder.matching(http.MethodGet, "/v2/org/acme/nico/site/routing-profile/tenant-edge")
			if cancel {
				assert.Empty(t, gets)
			} else {
				require.Len(t, gets, 1)
			}
		})
	}
}
