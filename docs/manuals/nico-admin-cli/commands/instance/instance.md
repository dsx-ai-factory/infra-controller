# `nico-admin-cli instance`

*[Tenant commands](../../tenant.md) › **instance***

## NAME

nico-admin-cli-instance - Instance related handling

## SYNOPSIS

```text
nico-admin-cli instance [-h|--help] <subcommands>
```

## DESCRIPTION

Instance related handling

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./instance-show.md) | Display instance information |
| [`reboot`](./instance-reboot.md) | Reboot instance, potentially applying firmware updates |
| [`release`](./instance-release.md) | De-allocate instance |
| [`allocate`](./instance-allocate.md) | Allocate instance |
| [`update-os`](./instance-update-os.md) | Update instance OS |
| [`update-extension-services`](./instance-update-extension-services.md) | Replace an instance's extension services |
| [`update-ib-config`](./instance-update-ib-config.md) | Update instance IB configuration |
| [`update-nv-link-config`](./instance-update-nv-link-config.md) | Update instance NVLink configuration |
| [`update-spx-config`](./instance-update-spx-config.md) | Update instance SPX configuration |

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
