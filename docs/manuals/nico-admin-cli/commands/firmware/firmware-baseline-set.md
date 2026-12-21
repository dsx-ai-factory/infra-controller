# `nico-admin-cli firmware baseline set`

*[Hardware commands](../../hardware.md) › [firmware](./firmware.md) › [baseline](./firmware-baseline.md) › **set***

## NAME

nico-admin-cli-firmware-baseline-set - Store a firmware manifest as a
baseline and assign it to a scope

## SYNOPSIS

```text
nico-admin-cli firmware baseline set [OPTIONS] --manifest-file <PATH> <--rack-profile-id <ID>|--rack-id <ID>|--device-id <ID>|--vendor <VENDOR> --model <MODEL>>
```

## DESCRIPTION

Store a source-of-truth (SOT) firmware manifest as a baseline and assign
it to a scope. The manifest must contain exactly one milestone and at
least one supported board with a version.

Pass exactly one scope: --rack-profile-id, --rack-id, --device-id, or
--vendor with --model. The rack profile, rack, or device must exist. A
vendor and model can be assigned before any host matches.

Assignment is per device type. A rack or rack profile is assigned every
type that has a board with a version in the manifest; other types keep
their earlier assignment. A device is assigned only its own type, and a
vendor and model only the compute type. For those two scopes, the
command fails with INVALID_ARGUMENT if the manifest has no board with a
version for that type.

When determining which baseline applies to a device, the narrowest
assignment wins: device, then rack, then rack profile. For host machines
outside racks: device, then vendor and model. A LenovoAMI host uses a
LenovoAMI assignment for its model before a Lenovo one.

The output lists narrower assignments that still win over this one as
overriding assignments. Only device types this command assigned are
checked; types reported as Kept are not.

Repeating the command leaves an assignment unchanged while it still
points to that baseline. If an intervening command assigned a different
baseline to the same scope and device type, the repeat replaces that
assignment.

The baseline ID is the product name and the milestone name, joined by an
underscore. For the same baseline ID, Core compares the product name,
milestone name, and normalized BoardSKUs, including artifact locations.
Differences in JSON formatting, object key order, Tests, and Tags leave
the comparison unchanged. Core keeps the original stored manifest when
the comparison matches and returns ALREADY_EXISTS when it differs.

The output reports one row per device type the scope has a baseline for,
in compute, switch, power shelf order. Set: the scope had no baseline
for this type. Replaced: the scope used another baseline, shown as
Previous Baseline. Unchanged: the scope already used this baseline.
Kept: the manifest has no board with a version for this type, so the
earlier baseline stays.

Put --format ascii-table (default), csv, json, or yaml and --output PATH
before the firmware subcommand. JSON/YAML prints one object with
baseline_id, assignments, overriding_assignments, and warnings; empty
lists are kept. The top-level baseline_id is the submitted baseline; a
Kept row's baseline_id is the earlier one. previous_baseline_id is null
except for Replaced. The ASCII table prints the baseline ID, the
assignments, any overriding assignments, and any warnings. CSV prints
one table with Section, Scope, Device Type, Change, Baseline, Previous
Baseline, Stored Baseline, and Warnings columns. Section is Assignment
or Overriding Assignment, cells that do not apply are empty, and Stored
Baseline and Warnings repeat on every row. Output defaults to stdout.
--output requires a path that does not exist and creates the file before
the operation, even if it later fails. If you retry after an output
failure, use stdout or a new path.

To look up IDs, run nico-admin-cli rack profile list, rack list, switch
list, power-shelf list, or machine show --hosts. After the command
succeeds, check the assignments and warnings in the output.

## OPTIONS

`--manifest-file <PATH>`

Path to the source-of-truth (SOT) firmware manifest JSON file. Format:
[SOT firmware-object JSON](../../../../operations/firmware-updates/rack-component-firmware.md#sot-firmware-object-json)

`--rack-profile-id <ID>`

Assign to devices in racks with this profile

`--rack-id <ID>`

Assign to devices in this rack

`--device-id <ID>`

Assign to one host machine, switch, or power shelf

`--vendor <VENDOR>`

Vendor of host machines outside racks: lenovo, lenovoami, gigacomputing,
dell, supermicro, hpe, nvidia, liteon, delta, sushy (requires --model)

`--model <MODEL>`

Model reported by the BMC, for host machines outside racks (requires
--vendor)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json --rack-profile-id NVL72
nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json --rack-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json --device-id fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg
nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json --vendor dell --model "PowerEdge R760"
nico-admin-cli --format json firmware baseline set --manifest-file ./firmware-sot.json --rack-profile-id NVL72
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
