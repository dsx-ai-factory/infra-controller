# `nico-admin-cli expected-rack-group update`

*[Tenant commands](../../tenant.md) › [expected-rack-group](./expected-rack-group.md) › **update***

## NAME

nico-admin-cli-expected-rack-group-update - Replace all fields of an
existing expected rack group

## SYNOPSIS

```text
nico-admin-cli expected-rack-group update <--protocol>
<--topology> [--rack] [--meta-name]
[--meta-description] [--label] [-h|--help]
<RACK_GROUP_ID>
```

## DESCRIPTION

Replace all fields of an existing expected rack group

While the group has NVLink domain declarations, its racks field must
remain unchanged. Topology, protocol, and metadata updates are still
allowed. Pending domain deletions still block changes to racks.

## OPTIONS

`--protocol <PROTOCOL>`

Replacement rack-management protocol identifier (required)

`--topology <TOPOLOGY>`

Replacement topology identifier (required)

`--rack <RACKS>`

Rack JSON; repeat for each rack. Example:
{"rack_id":"rack-01","members":[{"type":"Switch","manufacturer":"NVIDIA","id":"switch-01","position":19}]}
Both fields are required; use "members": [] for a rack without
devices. Member type must be Compute, Switch, or PowerShelf. Omitting
--rack supplies no racks. Member position is optional. Supply a
rack-unit (U) integer from 0 to 4294967295 when known

`--meta-name <META_NAME>`

Metadata name (ASCII, at most 256 characters). Defaults to empty

`--meta-description <META_DESCRIPTION>`

Metadata description (at most 1024 bytes). Defaults to empty

`--label <LABELS>`

Metadata label as KEY:VALUE; repeat for each label. Omission supplies no
labels

`-h, --help`

Print help (see a summary with '-h')

`<RACK_GROUP_ID>`

Existing external group ID

## Examples

```sh
nico-admin-cli expected-rack-group update nvl5-gp1-jhb01 --protocol NVLINK_V6 --topology gb200_nvl72r1_c2g4 --rack '{"rack_id":"rack-01","members":[{"type":"Switch","manufacturer":"NVIDIA","id":"switch-01","position":19}]}' --meta-name nvl5-gp1-jhb01 --label location.datacenter:JHB01
nico-admin-cli expected-rack-group update nvl5-gp1-jhb01 --protocol NVLINK_V6 --topology gb200_nvl72r1_c2g4
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
