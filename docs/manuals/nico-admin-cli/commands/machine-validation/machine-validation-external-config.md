# `nico-admin-cli machine-validation external-config`

*[Hardware commands](../../hardware.md) › [machine-validation](./machine-validation.md) › **external-config***

## NAME

nico-admin-cli-machine-validation-external-config - External config

## SYNOPSIS

```text
nico-admin-cli machine-validation external-config
[-h|--help] <subcommands>
```

## DESCRIPTION

External config

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli machine-validation external-config show --name my-config
nico-admin-cli machine-validation external-config add-update --name my-config --file-name ./config.toml --description "validation overrides"
nico-admin-cli machine-validation external-config remove --name my-config
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./machine-validation-external-config-show.md) | Show External config |
| [`add-update`](./machine-validation-external-config-add-update.md) | Update External config |
| [`remove`](./machine-validation-external-config-remove.md) | Remove External config |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
