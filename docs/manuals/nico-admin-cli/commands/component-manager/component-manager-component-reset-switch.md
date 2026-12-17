# `nico-admin-cli component-manager component-reset switch`

*[Hardware commands](../../hardware.md) › [component-manager](./component-manager.md) › [component-reset](./component-manager-component-reset.md) › **switch***

## NAME

nico-admin-cli-component-manager-component-reset-switch - Reset switches
by ID or BMC MAC

## SYNOPSIS

```text
nico-admin-cli component-manager component-reset --action <ACTION> switch <--switch-id <SWITCH_IDS>...|--mac-address <MAC_ADDRESSES>...>
```

## DESCRIPTION

Reset switches by ID or BMC MAC

## OPTIONS

`--switch-id <SWITCH_IDS>...`

Switch IDs to target

`--mac-address <MAC_ADDRESSES>...`

Device MAC addresses to target (BMC MAC for compute/switch, PMC MAC for
power shelf)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli component-manager component-reset --action bmc-reset switch --mac-address 00:11:22:33:44:55
nico-admin-cli component-manager component-reset --action sdn-factory-reset switch --switch-id sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60
nico-admin-cli component-manager component-reset --action nvos-factory-reset switch --switch-id sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60
nico-admin-cli component-manager component-reset --action sdn-factory-reset --domain-name nvl-domain switch --mac-address 00:11:22:33:44:55
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
