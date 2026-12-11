# `nico-admin-cli managed-host set-primary-interface`

*[Hardware commands](../../hardware.md) › [managed-host](./managed-host.md) › **set-primary-interface***

## NAME

nico-admin-cli-managed-host-set-primary-interface - Set the primary
interface (boot device) for the managed host

## SYNOPSIS

```text
nico-admin-cli managed-host set-primary-interface
[--force-reconcile] [--reboot] [-h|--help]
<HOST_MACHINE_ID> <INTERFACE_ID>
```

## DESCRIPTION

Set the primary interface for a managed host. The selected
machine-interface row, Admin network identity, and persisted desired
boot target update atomically. If the host has a DPU-backed Admin
interface, the selected interface must be on the Admin segment. The
machine-controller converges the BMC to the desired target when the host
is eligible.

## OPTIONS

`--force-reconcile`

Request a fresh machine-controller reconciliation even when this
interface is already selected. Sends only force_reconcile=true; servers
without force_reconcile support ignore it, while supporting servers
leave any required restart to machine-controller

`--reboot`

Deprecated compatibility option for servers without force_reconcile
support. Sends reboot=true and force_reconcile=true; supporting servers
treat it as reconciliation, while older servers force-restart the host
after changing the target

`-h, --help`

Print help (see a summary with '-h')

`<HOST_MACHINE_ID>`

ID of the host machine

`<INTERFACE_ID>`

ID of the machine interface to make primary (the boot device)

## Examples

```sh
nico-admin-cli managed-host set-primary-interface 12345678-1234-5678-90ab-cdef01234567 abcdef01-2345-6789-abcd-ef0123456789
nico-admin-cli managed-host set-primary-interface 12345678-1234-5678-90ab-cdef01234567 abcdef01-2345-6789-abcd-ef0123456789 --force-reconcile
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
