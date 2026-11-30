# Configure Expected Machine Interfaces <Badge intent="info">v2.1</Badge>

Expected Machine interface declarations tell NICo how to allocate addresses for
host, DPU OS, DPU BMC, and host BMC interfaces during ingestion, and reserve
DPU underlay loopbacks. Use the
`interfaces` array in an Expected Machine manifest to identify each interface
by MAC address or Cerebro physical name, assign its role, and select an IP
allocation policy.

Configure the network segments that contain these addresses before you upload
the Expected Machine manifest. See [IP and Network Configuration](ip-and-network-configuration.md)
for site network configuration and DHCP relay requirements.

## Interface Fields

Physical-interface entries support the fields below. For `dpu_loopback`, only
`mac_address`, `role`, `ip_allocation`, and `fixed_ip` are accepted; the MAC and
fixed address are required. See [loopback reservations](../manuals/networking/ip_resource_pools.md#deterministic-dpu-loopback-reservations)
for pool validation, matching, and lifecycle behavior.

| Field | Required | Description |
|---|---|---|
| `mac_address` | Unless `physical_ifname` is supplied | MAC address that identifies the interface. |
| `physical_ifname` | Unless `mac_address` is supplied | Physical interface identifier, such as `C1-1-L1`, as named in the Cerebro database. Must be nonempty. Both identifiers may be supplied. |
| `logical_ifname` | No | Logical interface name stored for inventory consumers. |
| `role` | No | Interface role: `host`, `dpu_os`, `dpu_bmc`, `host_bmc`, or `dpu_loopback`. The default is `host`. |
| `ip_allocation` | No | Address policy: `dynamic`, `fixed`, or `retained`. NICo can also infer the policy as described in [IP Allocation Policies](#ip-allocation-policies). |
| `fixed_ip` | For `fixed` | Address that NICo reserves for this interface. NICo rejects an unspecified (`0.0.0.0` or `::`), multicast, or IPv4 limited-broadcast (`255.255.255.255`) address, including the IPv4-mapped IPv6 form of each. |
| `network_segment_type` | No | Optional segment-type guard. Admin CLI manifest and RPC JSON values are Tenant `0`, Admin `1`, Underlay `2`, and HostInband `3`. The corresponding model names are `tenant`, `admin`, `underlay`, and `host_inband`. |
| `primary` | No | Marks a `host` interface as the host boot interface. At most one `host` interface can set this to `true`. |
| `nic_type` | No | Legacy segment hint. Use `network_segment_type` for new configurations. |
| `fixed_mask`, `fixed_gateway` | No | Compatibility metadata. These fields do not select the managed segment or allocate the address. |

Names are stored in the existing JSONB interface inventory. An entry must supply
a MAC address or a nonempty physical name; a logical name alone is insufficient.
Cerebro-only entries are retained as inventory, but do not participate in
MAC-based address allocation, interface prediction, or Astra NIC configuration
until name-to-MAC resolution is implemented.

## Interface Roles

Physical-interface roles support all three IP allocation policies.
`dpu_loopback` supports Fixed only and does not create a physical interface.

| Role | Interface | Primary behavior | Default policy |
|---|---|---|---|
| `host` | Host OS interface | Can be the one explicitly configured primary host interface. | `dynamic` |
| `dpu_os` | DPU ARM OS interface | Primary for its DPU. | `dynamic` |
| `dpu_bmc` | DPU BMC interface | Never primary. | `dynamic` |
| `host_bmc` | Host BMC interface | Never primary. A supplied MAC must match the top-level `bmc_mac_address`; an omitted MAC is filled from that value. | `retained` |
| `dpu_loopback` | DPU underlay loopback, identified by its OS/admin MAC | Excluded from primary selection. | `fixed`, inferred from required `fixed_ip` |

An Expected Machine can contain multiple `host`, `dpu_os`, and `dpu_bmc`
entries, but it can contain only one `host_bmc` entry. If you repeat a MAC
address to reserve separate IPv4 and IPv6 addresses, every entry for that MAC
must use the same role, except that `dpu_os` and `dpu_loopback` may share a
MAC. Each MAC supports one loopback declaration per address family. The
one-entry limit means `host_bmc` cannot use this duplicate-entry form.

The interface entry whose `mac_address` matches the top-level
`bmc_mac_address` must use the `host_bmc` role.

For host boot selection and DPU management policy, see
[Boot Interfaces and DPU Policies](boot-interfaces-and-dpu-modes.md).

## IP Allocation Policies

The DHCP, segment, and physical-interface lifetime rules below apply to
physical roles. Loopbacks use the existing loopback resource pools; an
undeclared family keeps automatic allocation, and edits do not readdress a
live DPU. See [loopback updates and lifecycle](../manuals/networking/ip_resource_pools.md#updates-and-lifecycle).

NICo uses the current Expected Machine configuration for each family's first
successful DHCP or Static allocation. IPv4 and IPv6 initialize independently.
The allocation behavior below requires the
[ExpectedMachine allocation implementation](https://github.com/dsx-ai-factory/infra-controller/pull/6012).

Choose one policy for each declared interface:

| Policy | Behavior |
|---|---|
| `dynamic` | NICo allocates an address from the segment selected by the DHCP relay or DHCPv6 link address. |
| `fixed` | NICo reserves `fixed_ip` as Static before serving DHCP for that address family. An explicit Fixed policy requires the address to belong to a configured managed prefix. |
| `retained` | NICo selects an address through DHCP and immediately stores it as Static. It remains reserved until explicit removal or deletion of the machine-interface record. |

`dynamic` and `retained` entries cannot include `fixed_ip`. A `fixed` entry
must include it.

NICo uses these defaults when `ip_allocation` is omitted:

| Configuration | Inferred policy |
|---|---|
| `fixed_ip` is present | `fixed` |
| `role` is `host_bmc` and `fixed_ip` is absent | `retained` |
| Any other physical role without `fixed_ip` | `dynamic` |

The `fixed_ip` inference preserves manifests created before explicit allocation
policies were available.

For repeated MAC entries, DHCP prefers a Fixed declaration for the requested
family, then an addressless Dynamic or Retained declaration. Equally applicable
declarations keep their list order. A Fixed declaration for only the other
family supplies interface metadata, but the requested family uses ordinary
DHCP; it does not inherit a Fixed reservation or retention.

### Address Allocation Lifetime

After a family has a DHCP or Static allocation, Expected Machine edits leave
its address and allocation type unchanged, even before machine association.
The first allocation of the other family still uses the current configuration.

Creating or associating an interface without allocating an address does not
select its allocation policy. A failed allocation also leaves the family free
to use corrected configuration on its next attempt.

An inferred SLAAC address does not prevent a first DHCP or Static allocation,
which can replace it. DHCPv6 `INFO_REQUEST` observation alone does not select
an allocation policy. However, NICo can create a Fixed reservation during that
request. The reservation counts as the family's first Static allocation even
though the response contains no address.

After lease expiry or explicit Static-address removal, NICo uses ordinary
DHCP for subsequent pool allocation while the machine-interface record remains.
It does not reapply Fixed or Retained configuration. Reserved segments still
reject clients without reservations.

A retained address is not written back to the Expected Machine configuration.
Deleting the interface record removes its addresses and per-family allocation
history. A recreated interface uses the current configuration, so later
ingestion can select a different Retained address.

Existing DHCP allocations keep their stored type during upgrade, including
allocations awaiting conversion to Static under the earlier Retained behavior.
Removal history begins when the updated address-removal code runs. NICo cannot
reconstruct earlier removals. If older code removed a family's allocation,
NICo can treat its next allocation as the first and apply the current
Expected Machine configuration.

To change an existing allocation, update the Expected Machine configuration
first, then explicitly assign or remove the address. The `assign-address`
command can replace a DHCP, SLAAC, or Static address. If the new address belongs
to a different network segment, the interface's address in the other family must
already belong to that segment; otherwise the command fails with
`FailedPrecondition` and changes nothing. Because `remove-address` removes only
Static addresses, first replace a DHCP or SLAAC address in the other family with
a Static address in the current segment, remove it, then assign the new address.
The `remove-address` command removes a Static address; it does not cause NICo
to reapply the Expected Machine allocation policy:

```bash
# Find the interface ID and its current addresses.
nico-admin-cli -a <api-url> machine-interfaces show
nico-admin-cli -a <api-url> machine-interfaces show-addresses <interface-id>

# Replace one Fixed address with another.
nico-admin-cli -a <api-url> machine-interfaces assign-address \
  <interface-id> <new-fixed-ip>

# Remove a Static address before returning the interface to Dynamic allocation.
nico-admin-cli -a <api-url> machine-interfaces remove-address \
  <interface-id> <current-static-ip>
```

Delete an unassociated preallocated interface with
`machine-interfaces delete <interface-id>` when the complete row must be
recreated during ingestion. See the
[machine interface command reference](../manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces.md)
for details.

Use whole-machine force deletion only when the machine requires complete
reingestion and the targeted commands cannot restore the configured state.
Force deletion removes the managed host and can remove all data and BMC
interface records:

```bash
nico-admin-cli -a <api-url> machine force-delete \
  --machine <machine-id> \
  --delete-interfaces \
  --delete-bmc-interfaces
```

Confirm that the Machine has no attached Instance. If it is assigned to an
Instance Type, add `--allow-delete-with-instance-type` to the command. Then
follow the [Force Delete Playbook](../playbooks/force_delete.md).

## Network Segment Selection

NICo selects a segment before it applies the optional
`network_segment_type` guard:

- For `dynamic` and `retained`, the DHCPv4 relay address or DHCPv6 link address
  selects the configured segment.
- For `fixed`, the managed prefix that contains `fixed_ip` selects the segment.

Except for the legacy `host` case described below, NICo rejects a request when
the selected segment has a different `network_segment_type`. The role does not
imply a segment type. For example, a `dpu_bmc` interface can request an
`underlay` guard, but the guard is still checked against the segment selected
from the DHCP request or fixed address.

A legacy `host` declaration that omits `ip_allocation` uses
`network_segment_type` only to narrow DHCP segment selection. It does not use
the field as a Fixed-address guard.

For new `fixed` declarations, put `fixed_ip` inside a configured managed
prefix. Older `host` declarations that omit `ip_allocation` retain the
`static-assignments` fallback. An inferred Fixed `host_bmc` declaration without
a segment guard can also use that fallback. Set `ip_allocation` explicitly for
new configurations.

### Allow Only Reserved Addresses

Set a network segment's `allocation_strategy` to `reserved` when that segment
must serve only addresses reserved in advance:

```toml
[networks.oob]
type = "underlay"
prefix = "198.51.100.0/24"
gateway = "198.51.100.1"
mtu = 1500
reserve_first = 5
allocation_strategy = "reserved"
```

On a reserved segment, configure a `fixed` Expected Machine reservation before
the interface sends DHCP. `dynamic` and `retained` declarations cannot acquire
their first address on a reserved segment because NICo does not create an
address when no reservation exists. The default segment allocation strategy is
`dynamic`.

## Configure All Interface Roles

The following `expected_machines.json` file shows the four physical roles in
the admin CLI manifest format. For a shared OS/loopback MAC example, see
[deterministic loopback reservations](../manuals/networking/ip_resource_pools.md#deterministic-dpu-loopback-reservations).
The fixed DPU OS address assumes `192.0.2.0/24` is a configured Admin prefix.
This format uses protobuf enum numbers for `network_segment_type`: Tenant `0`,
Admin `1`, Underlay `2`, and HostInband `3`.

```json
{
  "expected_machines": [
    {
      "bmc_mac_address": "02:00:00:00:00:01",
      "bmc_username": "root",
      "bmc_password": "<bmc-password>",
      "chassis_serial_number": "SERIAL-1",
      "interfaces": [
        {
          "mac_address": "02:00:00:00:00:10",
          "role": "host",
          "ip_allocation": "dynamic",
          "network_segment_type": 3,
          "primary": true
        },
        {
          "mac_address": "02:00:00:00:00:20",
          "role": "dpu_os",
          "ip_allocation": "fixed",
          "fixed_ip": "192.0.2.20",
          "network_segment_type": 1
        },
        {
          "mac_address": "02:00:00:00:00:21",
          "role": "dpu_bmc",
          "ip_allocation": "retained",
          "network_segment_type": 2
        },
        {
          "mac_address": "02:00:00:00:00:01",
          "role": "host_bmc",
          "ip_allocation": "retained",
          "network_segment_type": 2
        }
      ]
    }
  ]
}
```

Apply the complete table:

```bash
nico-admin-cli -a <api-url> em replace-all --filename expected_machines.json
```

The inline `--interfaces` option uses the same generated RPC JSON
representation. The `role` and `ip_allocation` fields accept the names shown
above, and `network_segment_type` uses the same enum numbers.

> **Security:** Values passed to `--bmc-password` can appear in shell history
> and process listings. Substitute credentials only in a protected
> administrative environment and follow your site's secret-handling policy.

```bash
nico-admin-cli -a <api-url> em add \
  --bmc-mac-address 02:00:00:00:00:01 \
  --bmc-username root \
  --bmc-password '<bmc-password>' \
  --chassis-serial-number SERIAL-1 \
  --interfaces '[{"mac_address":"02:00:00:00:00:20","role":"dpu_os","ip_allocation":"fixed","fixed_ip":"192.0.2.20","network_segment_type":1}]'
```

## Configure Host BMC Allocation

Keep the host BMC identity and credentials at the top level:

- `bmc_mac_address`
- `bmc_username`
- `bmc_password`
- `bmc_retain_credentials`

Use the matching `host_bmc` interface entry for its network allocation policy
and optional segment guard. Existing top-level `bmc_ip_address` and
`bmc_ip_allocation` fields remain supported. When both forms are present,
explicit top-level BMC address and allocation values override the nested
`host_bmc` values.

The top-level Auto compatibility policy selects Fixed when `bmc_ip_address` is
present and Retained otherwise.

In an admin CLI JSON file, `bmc_ip_allocation` uses `Auto`, `Dynamic`, `Fixed`,
or `Retained`. The `--bmc-ip-allocation` command-line option uses lowercase
values.

## Add IPv6 Reservation for a Host BMC with Fixed IPv4

When a host BMC already has a fixed IPv4 address configured via the top-level
`bmc_ip_address` field, you can add an IPv6 reservation for the same BMC
interface using the admin CLI `machine-interfaces assign-address` command. This
is an interface allocation, not a second fixed address in the Expected Machine
manifest. The top-level BMC fields support only one address; the IPv6
reservation lives on the machine interface record.

### Procedure

1. **Verify the target interface and existing state**
   ```bash
   # Find the interface UUID by MAC address
   nico-admin-cli -a <api-url> machine-interfaces show
   
   # Read the interface details (replace UUID with actual value)
   nico-admin-cli -a <api-url> machine-interfaces show-addresses <interface-uuid>
   ```
   Confirm:
   - The interface `interface_type` is `1` (BMC)
   - The `association_type` is `1` (machine)
   - The machine ID and segment ID match your inventory
   - The existing IPv4 address matches the expected `bmc_ip_address`
   - The interface does not already have an IPv6 address (or has the one you intend to replace)

2. **Ensure the network segment has an IPv6 prefix**
   The target segment must have an IPv6 prefix configured. Use `network-segment show`
   to confirm the segment has both IPv4 and IPv6 prefixes.

3. **Assign the IPv6 address**
   ```bash
   nico-admin-cli -a <api-url> machine-interfaces assign-address \
     <interface-uuid> <ipv6-address>
   ```
   This creates a Static IPv6 assignment on the existing machine interface. The
   IPv4 address remains unchanged.

4. **Verify the assignment**
   ```bash
   nico-admin-cli -a <api-url> machine-interfaces show-addresses <interface-uuid>
   ```
   Confirm the output shows:
   - IPv4 address: unchanged, `Type: static` (or `fixed`)
   - IPv6 address: the newly assigned address, `Type: static`

5. **Enable DHCPv6 on the segment**
   After verifying the static assignment, enable DHCPv6 on the segment if not
   already enabled. The BMC will receive the reserved IPv6 via stateful DHCPv6.

### Failure Conditions

Stop and do not proceed if:
- The interface cannot be identified (no matching MAC, machine, or segment)
- The interface already has a different IPv6 address assigned
- The target segment does not have an IPv6 prefix
- The IPv6 address is not within the segment's configured prefix

The assignment can replace an address in the same family (IPv6), but will not
affect the existing IPv4 address.

### Notes

- This procedure is for adding IPv6 to an *already-ingested* host BMC with a
  fixed IPv4. For initial ingestion with both families, use the Expected Machine
  manifest with both addresses.
- The top-level `bmc_ip_address` and `bmc_ip_allocation` fields remain
  unchanged; they continue to represent the IPv4 address.
- On a reserved segment, the IPv6 reservation must exist before enabling
  DHCPv6 clients. An IPv4 reservation does not provide a first IPv6 lease.

`em patch --interfaces` replaces the complete interface list for that Expected
Machine. An empty array clears the list. Omitting the option preserves the
stored list. This includes loopback reservations: resubmit any loopback
entries that should remain when replacing the list.

```bash
# Replace the complete list.
nico-admin-cli -a <api-url> em patch \
  --bmc-mac-address 02:00:00:00:00:01 \
  --interfaces '[{"mac_address":"02:00:00:00:00:10","role":"host","ip_allocation":"dynamic","primary":true}]'

# Clear the list.
nico-admin-cli -a <api-url> em patch \
  --bmc-mac-address 02:00:00:00:00:01 \
  --interfaces '[]'
```

`em update --filename` preserves the stored list when `interfaces` is omitted
or `null`, and clears it when `interfaces` is `[]`. `em replace-all` has no
stored list to preserve, so omitted or `null` results in an empty list.

Within a replacement list, omitting `role` for a matching stored MAC preserves
its physical-interface role. Preserving an omitted `dpu_loopback` role requires
both the MAC and `fixed_ip` to match the stored loopback. When changing a
loopback address, explicitly set `role: "dpu_loopback"`. Set `role` to
`unspecified` to reset a physical-interface role to `host`. Omitting
`ip_allocation` preserves the stored policy when the presence of `fixed_ip`
does not change. Set `ip_allocation` to `unspecified` to infer the policy
again. Omitting `network_segment_type` clears the stored segment guard.

Clearing the nested interface list does not clear top-level Host BMC address or
allocation fields.

## Backward Compatibility

Existing configurations do not need conversion:

- `host_nics` remains an input alias for `interfaces`.
- `--host_nics` remains a CLI alias for `--interfaces`.
- An entry without `role` remains a `host` interface.
- An entry with `fixed_ip` and no `ip_allocation` remains a fixed reservation.
- Top-level Host BMC allocation fields remain supported.

Use either `interfaces` or `host_nics` within one Expected Machine object, not
both. A manifest can use the old spelling for some machines and the new
spelling for others.
