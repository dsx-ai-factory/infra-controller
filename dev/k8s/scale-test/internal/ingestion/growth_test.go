// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package ingestion

import (
	"context"
	"os"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/inventory"
	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/probe"
	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/probeapi"
	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/result"
)

// grownSite is site() served by pod mat-0, ingested, and pod mat-1 added with rack r3, a host on it and its DPU.
func grownSite() *inventory.SiteInventory {
	s, r3 := site(), "r3"
	s.Pods[0].PodName = "mat-0"
	s.Pods = append(s.Pods, inventory.MatPod{PodName: "mat-1", Records: inventory.Response{CarbideAPIURL: "https://nico-api:1079", Racks: []inventory.RackIntent{rackIntent(r3)},
		Devices: []inventory.Device{{Kind: inventory.KindMachine, BmcMac: "EE:00", Serial: "m003", RackID: &r3}}, DPUs: []inventory.DPU{{BmcMac: "ff:00", ParentBmcMac: "EE:00"}}}})
	s.N = inventory.TypeCounts{RackGroup: 3, Rack: 3, Host: 3, DPU: 3, Switch: 1, PowerShelf: 1}
	return s
}

// restartingProbe reports a new probe process on every config read.
type restartingProbe struct {
	*fakeProbe
	starts float64
}

func (p *restartingProbe) Config(context.Context, probe.ConfigFilter) (probeapi.ConfigResponse, error) {
	p.starts++
	return probeapi.ConfigResponse{Metrics: &probeapi.MetricsInfo{ProcessStartSeconds: p.starts}}, nil
}

// TestGrowthDryRun: a dry run that adds MAT pods plans and journals only their writes, keeps a fresh base count per stage from the existing fleet, and is not
// ready when the run is real, a new pod is not served, a new pod's record exists already or the existing fleet is not wholly done and alone on the site.
func TestGrowthDryRun(t *testing.T) {
	for _, tc := range []struct {
		name, reason string
		dryRun       bool
		setup        func(r *runRig)
	}{
		{"clean", "", true, func(*runRig) {}},
		{"a real run", "growth: only a dry run can add MAT pods to an ingested site", false, func(*runRig) {}},
		{"an unserved new pod", "growth: new pod mat-2 is served by 0 MAT pods, 1 required", true, func(r *runRig) { r.test.s.Growth.NewPods = []string{"mat-2"} }},
		{"every pod new", "growth: every MAT pod is new", true, func(r *runRig) { r.test.s.Growth.NewPods = []string{"mat-0", "mat-1"} }},
		{"a new host record already present", "existingFleet: 1 records of the new pods already exist, first: host/ee:00", true, func(r *runRig) {
			r.probe.units = append(r.probe.units, record(probeapi.RecordTypeHost, "rec-EE:00", "EE:00", ""))
		}},
		{"a new rack group already present", "existingFleet: 1 records of the new pods already exist, first: rackGroup/r3", true, func(r *runRig) {
			r.probe.units = append(r.probe.units, record(probeapi.RecordTypeRackGroup, "g-r3", "", ""))
		}},
		{"a new rack record already present", "existingFleet: 1 records of the new pods already exist, first: rack/r3", true, func(r *runRig) {
			r.probe.units = append(r.probe.units, record(probeapi.RecordTypeRack, "r3", "", ""))
		}},
		{"an existing host not Ready", "existingFleet: 1 existing units are not done, first: unknown:notReady host/aa:00", true, func(r *runRig) {
			find(r.probe.units, "dev-AA:00").Stage = probeapi.StageRegistered
		}},
		{"a device the existing fleet does not serve", "existingFleet: 1 census problems, first: switch unit dev-x is not linked by a planned record", true, func(r *runRig) {
			r.probe.units = append(r.probe.units, unit(probeapi.UnitTypeSwitch, "dev-x", probeapi.StageReady))
		}},
		{"a probe restart during the census", "existingFleet: no single probe process served the census", true, func(r *runRig) {
			r.test.probe = &restartingProbe{fakeProbe: r.probe}
		}},
		{"a stage count off the fleet", "existingFleet: dpu.endToEnd base: 3 counted, the existing fleet has 2", true, func(r *runRig) {
			r.probe.extra = map[probeapi.UnitType]uint64{probeapi.UnitTypeDpu: 1}
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			r := newRunRig(t)
			r.inv, r.test.s.Growth.NewPods = grownSite(), []string{"mat-1"}
			tc.setup(r)
			out, d, err := r.run(t, context.Background(), tc.dryRun, 2*time.Hour)
			data, _ := os.ReadFile(r.j.Path())
			if tc.reason != "" {
				is(t, []any{err, out.Verdict, len(r.f.seen()), strings.Count(string(data), `"intent"`)}, []any{nil, result.NotReady, 0, 0}, "verdict, calls, intents")
				if !slices.ContainsFunc(out.Reasons, func(s string) bool { return strings.HasPrefix(s, tc.reason) }) {
					t.Errorf("reasons %q, want %q", out.Reasons, tc.reason)
				}
				return
			}
			base := d.Growth.Base[HostEndToEnd]
			is(t, []any{err, out.Verdict, len(r.f.seen()), strings.Count(string(data), `"intent"`), strings.Contains(string(data), "aa:00"), d.Plan.Host, d.Growth.Existing.Host,
				len(d.Growth.Base), base.Count, base.ProcessStartSeconds}, []any{nil, result.Go, 0, 3, false, uint64(1), uint64(2), 10, uint64(2), 100.0}, "a dry run of the new pod")
		})
	}
}
