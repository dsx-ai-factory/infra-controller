# `nico-admin-cli instance allocate`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **allocate***

## NAME

nico-admin-cli-instance-allocate - Allocate instance

## SYNOPSIS

```text
nico-admin-cli --cloud-unsafe-op <USERNAME> instance allocate [OPTIONS] --prefix-name <PREFIX_NAME> <--subnet <SUBNET>|--vpc-prefix-id <VPC_PREFIX_ID>|--flat-vpc-id <FLAT_VPC_ID>>
```

## DESCRIPTION

Allocate instances. Supply --cloud-unsafe-op `<USERNAME>` before
instance for every allocation mode.

## OPTIONS

`-n, --number <NUMBER>`

`-s, --subnet <SUBNET>`

The name of the network segment to assign to a PF

`-t, --tenant-org <TENANT_ORG>`

Tenant organization ID. Required when allocating by VPC prefix

`-p, --prefix-name <PREFIX_NAME>`

`--label-key <LABEL_KEY>`

The key of label instance to query

`--label-value <LABEL_VALUE>`

The value of label instance to query

`--network-security-group-id <NETWORK_SECURITY_GROUP_ID>`

The ID of a network security group to apply to the new instance upon
creation

`--instance-type-id <INSTANCE_TYPE_ID>`

The expected instance type id for the instance, which will be compared
to type ID set for the machine of the request

`--os <OS_JSON>`

OS definition in JSON format. Core requires this for allocation

`--spxconfig <SPX_JSON>`

SPX configuration in JSON format

`--vf-subnet <VF_SUBNET>`

The subnet to assign to a VF

`-v, --vpc-prefix-id <VPC_PREFIX_ID>`

The VPC prefix to assign to a PF

`--flat-vpc-id <FLAT_VPC_ID>`

Create an instance in the given "flat" VPC, for machines without DPUs

`--vf-vpc-prefix-id <VF_VPC_PREFIX_ID>`

The VPC prefix to assign to a VF

`--ip-address <IP_ADDRESS>`

Explicit IPv4 address to request for each PF interface

`--vf-ip-address <VF_IP_ADDRESS>`

Explicit IPv4 address to request for each VF interface

`--ipv6-vpc-prefix-id <IPV6_VPC_PREFIX_ID>`

IPv6 VPC prefix to pair with each PF vpc-prefix-id for dual-stack

`--ipv6-vf-prefix-id <IPV6_VF_PREFIX_ID>`

IPv6 VPC prefix to pair with each VF vf-vpc-prefix-id for dual-stack

`--ipv6-ip-address <IPV6_IP_ADDRESS>`

Explicit IPv6 address to request for each PF interface (dual-stack)

`--ipv6-vf-ip-address <IPV6_VF_IP_ADDRESS>`

Explicit IPv6 address to request for each VF interface (dual-stack)

`--machine-id <MACHINE_ID>`

The machine ids for the machines to use (instead of searching)

`--transactional`

Use batch API for all-or-nothing allocation (requires --number > 1)

`--extension-service <SERVICE_JSON>`

Request an extension service on each instance. Pass a JSON object with
service_id, version, and optional service_vpc_ids. Repeat with a
different service ID for each selection. Use the exact version from
extension-service show (stable V1 for DPF Helm). Supply one VPC UUID in
service_vpc_ids for a service with a registered interface. For other
services, omit service_vpc_ids or supply an empty array. Core may return
FAILED_PRECONDITION if service networking is unavailable. Sequential
allocation can create some instances before the command exits with an
error. Check which instances were created before retrying.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli --cloud-unsafe-op test-operator instance allocate --prefix-name eth0 --tenant-org fds34511233a --vpc-prefix-id 12345678-1234-5678-90ab-cdef01234567 --os '{"phone_home_enabled":false,"run_provisioning_instructions_on_every_boot":false,"variant":{"Ipxe":{"ipxe_script":"#!ipxe\nchain https://boot.example.com/install.ipxe\n"}}}'
nico-admin-cli --cloud-unsafe-op test-operator instance allocate --prefix-name eth0 --tenant-org fds34511233a --subnet tenant-segment --os '{"phone_home_enabled":false,"run_provisioning_instructions_on_every_boot":false,"variant":{"Ipxe":{"ipxe_script":"#!ipxe\nchain https://boot.example.com/install.ipxe\n"}}}'
nico-admin-cli --cloud-unsafe-op test-operator instance allocate --number 4 --prefix-name eth0 --tenant-org fds34511233a --vpc-prefix-id 12345678-1234-5678-90ab-cdef01234567 --os '{"phone_home_enabled":false,"run_provisioning_instructions_on_every_boot":false,"variant":{"Ipxe":{"ipxe_script":"#!ipxe\nchain https://boot.example.com/install.ipxe\n"}}}'
nico-admin-cli --cloud-unsafe-op test-operator instance allocate --number 4 --prefix-name eth0 --transactional --tenant-org fds34511233a --vpc-prefix-id 12345678-1234-5678-90ab-cdef01234567 --os '{"phone_home_enabled":false,"run_provisioning_instructions_on_every_boot":false,"variant":{"Ipxe":{"ipxe_script":"#!ipxe\nchain https://boot.example.com/install.ipxe\n"}}}'
nico-admin-cli --cloud-unsafe-op test-operator instance allocate --prefix-name eth0 --tenant-org fds34511233a --vpc-prefix-id 12345678-1234-5678-90ab-cdef01234567 --machine-id fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0 --instance-type-id abcdef01-2345-6789-abcd-ef0123456789 --network-security-group-id 12345678-1234-5678-90ab-cdef01234567 --os '{"phone_home_enabled":false,"run_provisioning_instructions_on_every_boot":false,"variant":{"Ipxe":{"ipxe_script":"#!ipxe\nchain https://boot.example.com/install.ipxe\n"}}}'
nico-admin-cli --cloud-unsafe-op test-operator instance allocate --prefix-name eth0 --tenant-org fds34511233a --vpc-prefix-id 23072a44-0eb6-4867-9c2d-c65130b7134c --extension-service '{"service_id":"12345678-1234-5678-90ab-cdef01234567","version":"V1-T1720000000000000","service_vpc_ids":["abcdef01-2345-6789-abcd-ef0123456789"]}' --os '{"phone_home_enabled":false,"run_provisioning_instructions_on_every_boot":false,"variant":{"Ipxe":{"ipxe_script":"#!ipxe\nchain https://boot.example.com/install.ipxe\n"}}}'
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
