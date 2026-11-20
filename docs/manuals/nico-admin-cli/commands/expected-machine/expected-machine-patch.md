# `nico-admin-cli expected-machine patch`

*[Tenant commands](../../tenant.md) › [expected-machine](./expected-machine.md) › **patch***

## NAME

nico-admin-cli-expected-machine-patch - Patch an expected machine.

## SYNOPSIS

```text
nico-admin-cli expected-machine patch
[-a|--bmc-mac-address] [--id]
[-u|--bmc-username] [-p|--bmc-password]
[-s|--chassis-serial-number]
[-d|--fallback-dpu-serial-number] [--meta-name]
[--meta-description] [--label] [--extended]
[--sku-id] [--rack-id]
[--default_pause_ingestion_and_poweron] [--dpf-enabled]
[--bmc-ip-address] [--bmc-retain-credentials]
[--dpu-policy] [--bmc-ip-allocation] [--interfaces]
[--disable-lockdown] [--retain-hbn-config-on-boot]
[--sort-by] [-h|--help]
```

## DESCRIPTION

Patch an expected machine.

Select the machine by either BMC MAC address or ID. Supplied fields
replace their stored values; omitted fields remain unchanged. Supplied
labels replace the whole label collection. An empty metadata name or
description clears that field. An empty interfaces array clears the
stored list. BMC address and interface updates also reconcile the
associated static interface configuration.

Supply a BMC username, password, or both. Each omitted credential field
keeps its stored value. Core PATCH rejects empty selected credentials. A
selected chassis serial must contain 4-32 ASCII letters, digits,
hyphens, or underscores. Legacy fallback uses the validation rules on
the older server.

Supply at least one update field.

The command first tries Core PATCH, which merges selected fields
atomically. It falls back to the legacy update on `Unimplemented` or
`PermissionDenied`, or when a MAC lookup returns no ID. The legacy
machine update reads the record, merges changes locally, and replaces
it. Concurrent changes can be overwritten on that path. The legacy
request still requires authorization. Other PATCH errors and failed
legacy updates remain errors.

[Core PATCH RPCs](https://github.com/dsx-ai-factory/infra-controller/pull/6359)

## OPTIONS

`-a, --bmc-mac-address <BMC_MAC_ADDRESS>`

BMC MAC Address of the expected machine

`--id <ID>`

ID (UUID) of the expected machine to patch.

`-u, --bmc-username <BMC_USERNAME>`

BMC username of the expected machine

`-p, --bmc-password <BMC_PASSWORD>`

BMC password of the expected machine

`-s, --chassis-serial-number <CHASSIS_SERIAL_NUMBER>`

Replace the chassis serial number. Core PATCH requires 4-32 ASCII
letters, digits, hyphens, or underscores

`-d, --fallback-dpu-serial-number <DPU_SERIAL_NUMBER>`

Serial number of the DPU attached to the expected machine. This option
should be used only as a last resort for ingesting those servers whose
BMC/Redfish do not report serial number of network devices. This option
can be repeated.

`--meta-name <META_NAME>`

Replace the metadata name (Core PATCH: ASCII, at most 256 characters).
An empty value clears it; omission preserves it

`--meta-description <META_DESCRIPTION>`

Replace the metadata description (Core PATCH: at most 1024 bytes). An
empty value clears it; omission preserves it

`--label <LABEL>`

Replace all metadata labels with the supplied key or key:value entries.
Repeat for each label. Duplicate keys are rejected; label order is not
preserved. Core PATCH allows up to 16 keys. Keys must be nonempty ASCII
and at most 255 characters; values allow at most 255 bytes. Whitespace
around each key and value is trimmed. Omission preserves labels

`--extended`

Extended result output.

This is used by measured boot, where basic output contains just what you
probably care about, and "extended" output also dumps out all the
internal UUIDs that are used to associate instances.

`--sku-id <SKU_ID>`

Replace the expected machine SKU ID. Omission preserves it

`--rack-id <RACK_ID>`

Replace the expected machine rack ID. Omission preserves it

`--default_pause_ingestion_and_poweron <DEFAULT_PAUSE_INGESTION_AND_POWERON>`

Initial pause state applied when the BMC endpoint for this machine is
first explored. `true` pauses ingestion and automatic power-on;
`false` pauses neither. Omit to preserve the existing Expected Machine
value. Changes do not affect an endpoint that has already been
explored.

*Possible values:*

> - true
>
> - false

`--dpf-enabled <DPF_ENABLED>`

Whether DPF is enabled for this machine. Omit to preserve the existing
value.

*Possible values:*

> - true
>
> - false

`--bmc-ip-address <BMC_IP_ADDRESS>`

Static BMC IP (updates pre-allocated machine_interface when safe, same
as expected switches). Must not be unspecified, multicast, or IPv4
limited broadcast, including the IPv4-mapped IPv6 form of each

`--bmc-retain-credentials <BMC_RETAIN_CREDENTIALS>`

When true, site-explorer skips BMC password rotation and stores
factory-default credentials in Vault as-is

*Possible values:*

> - true
>
> - false

`--dpu-policy <DPU_POLICY>`

Per-host DPU policy. `manage`: inherit the site policy, which defaults
to managing DPUs; `nic`: configure DPU hardware as plain NICs;
`ignore`: do not configure or attach DPU hardware. Unset preserves the
existing per-host value. The previous `use-as-nic` value remains
accepted as an alias. The legacy `--dpu-mode` flag also remains
accepted: `dpu-mode` maps to `manage`, `nic-mode` to `nic`, and
`no-dpu` to `ignore`.

*Possible values:*

> - manage
>
> - nic
>
> - ignore

`--bmc-ip-allocation <BMC_IP_ALLOCATION>`

Per-host control over IP assignment and retention for this BMC. `auto`
(default): infer from `--bmc-ip-address` -- a configured address is
`fixed`, no address is `retained`; `dynamic`: a normal DHCP lease
that may expire and change; `fixed`: the operator-specified
`--bmc-ip-address` (static); `retained`: an auto-allocated DHCP
address that stays static for the lifetime of its machine-interface
record; `preserved`: reserve the first stateful DHCP address in each
family for the BMC MAC, even after the interface is deleted. An explicit
`fixed` policy replaces that family's parked reservation on successful
preallocation; `dynamic` or `retained` replaces it on successful
DHCP assignment. Only assignments on admin, underlay, or host_inband
replace reservations. Editing or omitting the policy does not release
one. Selecting `dynamic`, `retained`, or `preserved` clears a
stored fixed address; do not supply a nonempty `--bmc-ip-address` with
these policies. Omission leaves the policy unchanged unless
`--interfaces` changes the Host BMC; `unspecified` resets it to
`auto`.

*Possible values:*

> - unspecified
>
> - auto
>
> - dynamic
>
> - fixed
>
> - retained
>
> - preserved

`--interfaces <INTERFACES>`

Interfaces as a JSON array of ExpectedInterface objects (fields:
mac_address, physical_ifname, logical_ifname, role, ip_allocation,
network_segment_type, fixed_ip, fixed_mask, fixed_gateway, primary;
legacy: nic_type). Accepted values:
role=host|dpu_os|dpu_bmc|host_bmc|dpu_loopback|unspecified and
ip_allocation=dynamic|fixed|retained|preserved|unspecified.
Preserved reserves the first stateful DHCP address in each family for
the MAC across interface deletion. Omit fixed_ip and identify the
interface by mac_address. A host_bmc entry identified by physical_ifname
alone uses the machine's BMC MAC. The selected segment must be admin,
underlay, or host_inband, not tenant. A host admin link served by its
DPU cannot use Preserved because its address can move to another MAC
during failover. An explicit `fixed` policy replaces that family's
parked reservation on successful preallocation; `dynamic` or
`retained` replaces it on successful DHCP assignment. Only assignments
on admin, underlay, or host_inband replace reservations. Editing or
omitting the policy does not release one. dpu_loopback requires fixed_ip
and only supports fixed allocation, explicit or inferred.
network_segment_type uses protobuf enum numbers: tenant=0, admin=1,
underlay=2, host_inband=3. Replaces the full interface list for the
machine, including loopback reservations. For a matching stored MAC,
omitting role preserves the stored physical-interface role. An omitted
dpu_loopback role is preserved only when both MAC and fixed_ip match the
stored loopback; changing its address requires explicit
role=dpu_loopback. role=unspecified resets a physical-interface role to
host. Omitting ip_allocation preserves the stored policy when the
presence of fixed_ip is unchanged; ip_allocation=unspecified resets it
to fixed_ip inference. Omitting any other optional interface field,
including network_segment_type, clears its stored value.

`--disable-lockdown <DISABLE_LOCKDOWN>`

Set true to skip server lockdown during lifecycle management, or false
to lock down after BIOS configuration. Omission preserves the stored
setting

*Possible values:*

> - true
>
> - false

`--retain-hbn-config-on-boot <RETAIN_HBN_CONFIG_ON_BOOT>`

If true, designate the machine for HBN configuration retention on boot.
NICo validates the address policies; this flag does not configure HBN or
guarantee an offline boot. The host BMC and every declared DPU BMC/OS
interface must use fixed, retained, or preserved. Only a machine
explicitly configured with --dpu-policy ignore may omit the DPU BMC and
DPU OS declarations. DHCP-learned management addresses must be acquired
before an offline boot. Omission leaves the designation unchanged; false
removes it.

*Possible values:*

> - true
>
> - false

`--sort-by <SORT_BY> [default: primary-id]`

Sort output by specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --sku-id DGX-H100-640GB
nico-admin-cli expected-machine patch --id 12345678-1234-5678-90ab-cdef01234567 --sku-id DGX-H100-640GB
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --sku-id DGX-H100-640GB --label env:prod --label team:platform --meta-description ""
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --bmc-password mynewpassword
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --bmc-username admin
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --dpu-policy ignore
nico-admin-cli expected-machine patch --id 12345678-1234-5678-90ab-cdef01234567 --bmc-ip-allocation preserved
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --interfaces '[{"mac_address":"02:00:00:00:20:01","fixed_ip":"192.0.2.10"}]'
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --interfaces '[{"mac_address":"02:00:00:00:20:01","role":"dpu_loopback","fixed_ip":"198.51.100.20"}]'
nico-admin-cli expected-machine patch --id 12345678-1234-5678-90ab-cdef01234567 --interfaces '[{"mac_address":"02:00:00:00:20:01","role":"host","ip_allocation":"preserved","network_segment_type":3}]'
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --interfaces '[]'
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --interfaces '[{"mac_address":"02:00:00:00:20:01","role":"unspecified","ip_allocation":"unspecified","fixed_ip":"192.0.2.10"}]'
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --retain-hbn-config-on-boot true
nico-admin-cli expected-machine patch --bmc-mac-address 00:11:22:33:44:55 --retain-hbn-config-on-boot false
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
