#!/usr/bin/env python3
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Backfill rack-unit positions of expected rack group members from Core inventory.

With managed_domain enabled, Core creates a default NVLink Domain only for a
rack group whose Compute and Switch members all have a position. This script
fills those positions for racks that have none.

For each rack, it reads the slot numbers of the discovered host machines and
switches in that rack, sorts them, and assigns them in order to the rack's
Compute and Switch members, by type. A member's position is its slot number
plus --base. Member identities are not matched to trays: Domain slots depend
only on each type's set of positions, not on which member holds which.

A rack is skipped and reported when:
- some, but not all, of its Compute and Switch members already have a position;
- a type's member count differs from the number of discovered trays of that type;
- a discovered tray has no slot number, or two trays of a type share one;
- its lowest compute slot is not 1, since Core numbers the lowest Compute
  position as slot 1;
- the planned positions would not form a Domain in Core: the rack has Switch
  members but no Compute member, a Switch would sit below the lowest Compute
  position, or a slot would exceed 2147483647.

With --fallback-sequential, a rack without any discovered tray instead numbers
its Compute and Switch members base+1, base+2, ... in declaration order. That
is only correct when the members are declared in physical order, starting
with a Compute member.

The script prints its plan and changes nothing unless --apply is given. Updates
apply in one transaction, and none apply if a planned group changed since it
was read.

Run psql against the Core database, for example:
  backfill-rack-group-positions.py --psql "psql postgresql://user@host/nico"
  backfill-rack-group-positions.py \\
      --psql "kubectl exec -i -n nico-system nico-pg-0 -- psql -U postgres nico"
"""

import argparse
import json
import shlex
import subprocess
import sys
from collections import defaultdict

DOMAIN_TYPES = ("Compute", "Switch")
DOLLAR_TAG = "$backfill_positions$"


def run_psql(psql, sql):
    """Run sql through psql and return its unaligned, tuples-only output."""
    command = shlex.split(psql) + ["-X", "-At", "-v", "ON_ERROR_STOP=1", "-f", "-"]
    result = subprocess.run(command, input=sql, capture_output=True, text=True)
    if result.returncode != 0:
        sys.exit(f"psql failed: {result.stderr.strip()}")
    return result.stdout


def load_groups(psql):
    output = run_psql(
        psql,
        "SELECT COALESCE(json_agg(json_build_object("
        "'id', rack_group_id, 'racks', racks) ORDER BY rack_group_id), '[]') "
        "FROM expected_rack_groups;",
    )
    return json.loads(output)


def load_slots(psql):
    """Return {rack_id: {type: [slot_number or None, ...]}} of discovered trays."""
    output = run_psql(
        psql,
        "SELECT COALESCE(json_agg(json_build_object("
        "'rack_id', rack_id, 'type', type, 'slot', slot_number)), '[]') FROM ("
        " SELECT rack_id, 'Compute' AS type, slot_number FROM machines"
        "  WHERE rack_id IS NOT NULL AND id LIKE 'fm100h%'"
        " UNION ALL"
        " SELECT rack_id, 'Switch', slot_number FROM switches"
        "  WHERE rack_id IS NOT NULL AND deleted IS NULL) trays;",
    )
    slots = defaultdict(lambda: defaultdict(list))
    for tray in json.loads(output):
        slots[tray["rack_id"]][tray["type"]].append(tray["slot"])
    return slots


# Core stores a member position as an unsigned 32-bit integer.
MAX_POSITION = 4294967295
# Core's largest Domain slot index.
MAX_SLOT = 2147483647


def core_rejection(members, assignment):
    """Return why Core would not derive Domain members from the planned
    positions, or None. Mirrors derive_managed_members in Core."""
    planned = [(m["type"], assignment[i]) for i, m in members]
    compute = [position for t, position in planned if t == "Compute"]
    if not compute:
        return "Switch members but no Compute member to anchor slot 1"
    anchor = min(compute)
    for component_type, position in planned:
        slot = position - anchor + 1
        if slot < 1:
            return f"a {component_type} position is below the lowest Compute position"
        if slot > MAX_SLOT:
            return f"a {component_type} slot exceeds {MAX_SLOT}"
    return None


def plan_rack(rack, discovered, base, fallback_sequential):
    """Return ({member index: position}, None) or (None, skip reason)."""
    members = [
        (index, member)
        for index, member in enumerate(rack["members"])
        if member.get("type") in DOMAIN_TYPES
    ]
    if not members:
        return {}, None
    positioned = [m for _, m in members if m.get("position") is not None]
    if len(positioned) == len(members):
        return {}, None
    if positioned:
        return None, (
            f"{len(positioned)} of {len(members)} Compute and Switch members "
            "already have a position"
        )

    if not any(discovered.get(t) for t in DOMAIN_TYPES):
        if not fallback_sequential:
            return None, "no discovered trays (see --fallback-sequential)"
        if base + len(members) > MAX_POSITION:
            return None, f"a position exceeds {MAX_POSITION}; lower --base"
        assignment = {index: base + n for n, (index, _) in enumerate(members, 1)}
        reason = core_rejection(members, assignment)
        return (None, reason) if reason else (assignment, None)

    assignment = {}
    for component_type in DOMAIN_TYPES:
        indexes = [i for i, m in members if m["type"] == component_type]
        slots = discovered.get(component_type, [])
        if len(indexes) != len(slots):
            return None, (
                f"{len(indexes)} {component_type} members but "
                f"{len(slots)} discovered {component_type} trays"
            )
        if None in slots:
            return None, f"a discovered {component_type} tray has no slot number"
        if len(set(slots)) != len(slots):
            return None, f"discovered {component_type} trays share a slot number"
        for index, slot in zip(indexes, sorted(slots)):
            assignment[index] = slot + base
    compute = discovered.get("Compute", [])
    if compute and min(compute) != 1:
        return None, (
            f"lowest compute slot is {min(compute)}; Core numbers the lowest "
            "Compute position as slot 1"
        )
    if any(position > MAX_POSITION for position in assignment.values()):
        return None, f"a position exceeds {MAX_POSITION}; lower --base"
    reason = core_rejection(members, assignment)
    return (None, reason) if reason else (assignment, None)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--psql", default="psql",
        help="psql command connected to the Core database (default: psql)",
    )
    parser.add_argument(
        "--base", type=int, default=10,
        help="position = slot number + base (default: 10, the GB200 NVL72 layout)",
    )
    parser.add_argument(
        "--fallback-sequential", action="store_true",
        help="number members of racks without discovered trays from base+1 in "
        "declaration order; the first declared member must be Compute",
    )
    parser.add_argument(
        "--rack-group", action="append", default=[],
        help="limit to this rack group ID; repeat for several",
    )
    parser.add_argument(
        "--apply", action="store_true", help="write the positions (default: dry run)"
    )
    args = parser.parse_args()
    if args.base < 0:
        parser.error("--base must not be negative")

    groups = load_groups(args.psql)
    if args.rack_group:
        groups = [g for g in groups if g["id"] in args.rack_group]
    slots = load_slots(args.psql)

    updates = []
    skipped = 0
    for group in groups:
        racks = group["racks"]
        group["read_racks"] = json.dumps(racks)
        changed = False
        for rack in racks:
            assignment, reason = plan_rack(
                rack, slots.get(rack["rack_id"], {}), args.base,
                args.fallback_sequential,
            )
            if reason:
                skipped += 1
                print(f"skip  {group['id']} rack {rack['rack_id']}: {reason}")
                continue
            for index, position in sorted(assignment.items()):
                member = rack["members"][index]
                print(
                    f"set   {group['id']} rack {rack['rack_id']} "
                    f"{member['type']} {member['id']}: position {position}"
                )
                member["position"] = position
                changed = True
        if changed:
            updates.append(group)

    print(
        f"{len(updates)} rack groups to update, {skipped} racks skipped "
        f"of {len(groups)} rack groups"
    )
    if not args.apply or not updates:
        if updates:
            print("dry run: rerun with --apply to write these positions")
        return

    statements = []
    for group in updates:
        new_racks, old_racks = json.dumps(group["racks"]), group["read_racks"]
        for text in (group["id"], new_racks, old_racks):
            if DOLLAR_TAG in text:
                sys.exit(f"rack group {group['id']} contains {DOLLAR_TAG}")
        statements.append(
            f"UPDATE expected_rack_groups SET racks = {DOLLAR_TAG}{new_racks}{DOLLAR_TAG}::jsonb"
            f" WHERE rack_group_id = {DOLLAR_TAG}{group['id']}{DOLLAR_TAG}"
            f" AND racks = {DOLLAR_TAG}{old_racks}{DOLLAR_TAG}::jsonb;"
            " GET DIAGNOSTICS n = ROW_COUNT; total := total + n;"
        )
    run_psql(
        args.psql,
        "DO $do$ DECLARE n int; total int := 0; BEGIN "
        + " ".join(statements)
        + f" IF total <> {len(updates)} THEN RAISE EXCEPTION"
        " 'a rack group changed while the script ran; nothing written'; END IF;"
        " END $do$;",
    )
    print(f"updated {len(updates)} rack groups")


if __name__ == "__main__":
    main()
