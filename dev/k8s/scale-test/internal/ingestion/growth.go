// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package ingestion

import (
	"context"
	"fmt"
	"maps"
	"slices"
	"time"

	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/inventory"
	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/probe"
	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/probeapi"
	"github.com/NVIDIA/infra-controller/dev/k8s/scale-test/internal/result"
)

// Growth names the MAT pods an ingestion adds to an ingested site, by their inventory.PodNameLabel. The other pods are the existing fleet. Empty is a greenfield
// run.
type Growth struct {
	NewPods []string `yaml:"newPods"`
}

// growthDetail is the new pods, the existing fleet's counts and each stage's fresh count of that fleet with the sweep that counted it: the base the new
// cohort's stage timing starts from.
type growthDetail struct {
	NewPods  []string                                `json:"newPods"`
	Existing inventory.TypeCounts                    `json:"existing"`
	Base     map[result.StageID]probeapi.SummaryBase `json:"base"`
}

// grow splits the served inventory into the existing fleet and the new pods, plans only the new pods' writes and proves the existing fleet. Only a dry run is
// admitted: a real run needs the new cohort's stage timing and reconciliation, which this run does not do yet.
func (in *ingest) grow(ctx context.Context, until time.Time, fail func(name, why string)) {
	names := in.t.s.Growth.NewPods
	in.d.Growth = &growthDetail{NewPods: names, Base: map[result.StageID]probeapi.SummaryBase{}}
	if !in.rc.DryRun {
		fail("growth", "only a dry run can add MAT pods to an ingested site")
	}
	served := map[string]int{}
	for _, p := range in.inv.Pods {
		served[p.PodName]++
	}
	for _, n := range names {
		if served[n] != 1 {
			fail("growth", fmt.Sprintf("new pod %s is served by %d MAT pods, 1 required", cut(n), served[n]))
			return
		}
	}
	isNew := func(p *inventory.MatPod) bool { return slices.Contains(names, p.PodName) }
	old, cohort := in.inv.Select(func(p *inventory.MatPod) bool { return !isNew(p) }), in.inv.Select(isNew)
	if len(old.Pods) == 0 {
		fail("growth", "every MAT pod is new: run without growth.newPods")
		return
	}
	oldPlan, _, err := Records(&old)
	if err == nil {
		in.plan, in.recs, err = Records(&cohort)
	}
	if err != nil {
		fail("writePlan", err.Error())
		return
	}
	in.inv, in.stages, in.d.Plan, in.d.Growth.Existing = &cohort, Stages(cohort.N), cohort.N, old.N
	in.census(ctx, until, &old, oldPlan, fail)
}

// census proves the existing fleet from fresh reads before any write: every unit it serves is done in every stage, the site has no unit it does not serve and
// no record of a new pod, and each stage's fresh count is the fleet's own. It keeps each count as the stage's base.
func (in *ingest) census(ctx context.Context, until time.Time, old *inventory.SiteInventory, plan WritePlan, fail func(name, why string)) {
	p := in.t.probe
	process := func() float64 {
		if cfg, err := p.Config(ctx, probe.ConfigFilter{}); err == nil && cfg.Metrics != nil {
			return cfg.Metrics.ProcessStartSeconds
		}
		return 0
	}
	start := process()
	defer func() {
		if start == 0 || process() != start {
			fail("existingFleet", "no single probe process served the census")
		}
	}()
	end := endUnits(func(f probeapi.Filter) endRead {
		u, err := probe.AllUnits(ctx, p, until, f, nil)
		if err != nil {
			return endRead{err: why(err)}
		}
		return endRead{units: u}
	})
	accepted := map[WriteKey]KeyOutcome{}
	for _, k := range plan.keys() {
		accepted[k] = KeyOutcome{Status: Sent}
	}
	rec, isNew, present := reconcile(plan, old, accepted, end), map[WriteKey]bool{}, []string{}
	for _, k := range in.plan.UnitKeys() {
		isNew[k] = true
	}
	for _, r := range end.Records {
		for i := range r.units {
			if k, _, ok := recordKey(&r.units[i]); ok && isNew[k] {
				present = append(present, string(k))
			}
		}
	}
	groups, err := probe.AllUnits(ctx, p, until, probeapi.Filter{Type: probeapi.UnitTypeExpectedRecord, RecordType: new(probeapi.RecordTypeRackGroup)}, nil)
	if err != nil {
		rec.ReadErrors = append(rec.ReadErrors, "rack_group expected records: "+why(err))
	}
	for _, pod := range in.inv.Pods { // the new pods
		for _, r := range pod.Records.Racks {
			if slices.ContainsFunc(groups, func(u probeapi.Unit) bool { return u.ID == r.Group.RackGroupID }) {
				present = append(present, string(GroupKey(r.RackID)))
			}
		}
	}
	if slices.Sort(present); len(present) > 0 {
		fail("existingFleet", fmt.Sprintf("%d records of the new pods already exist, first: %s", len(present), cut(present[0])))
	}
	if l := slices.Concat(rec.ReadErrors, rec.Unexpected, rec.Pending); len(l) > 0 {
		fail("existingFleet", fmt.Sprintf("%d census problems, first: %s", len(l), cut(l[0])))
	}
	if open := outcomes(Stages(old.N), rec); len(open) > 0 {
		first := slices.Sorted(maps.Keys(open))[0]
		fail("existingFleet", fmt.Sprintf("%d existing units are not done, first: %s %s", len(slices.Concat(slices.Collect(maps.Values(open))...)), first, open[first][0]))
	}
	for _, st := range Stages(old.N) {
		switch r, err := freshRead(ctx, p, st.Filter); {
		case err != nil:
			fail("existingFleet", fmt.Sprintf("%s base: %s", st.ID, why(err)))
		case r.Count != st.N:
			fail("existingFleet", fmt.Sprintf("%s base: %d counted, the existing fleet has %d", st.ID, r.Count, st.N))
		default:
			in.d.Growth.Base[st.ID] = probeapi.SummaryBase{Count: r.Count, ProcessStartSeconds: start, SweepStart: r.SweepStart, ReadAt: r.ReadAt}
		}
	}
}
