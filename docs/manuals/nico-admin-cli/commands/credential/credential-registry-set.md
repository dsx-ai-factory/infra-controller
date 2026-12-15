# `nico-admin-cli credential registry set`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › [registry](./credential-registry.md) › **set***

## NAME

nico-admin-cli-credential-registry-set - Set credentials for a container
registry

## SYNOPSIS

```text
nico-admin-cli credential registry set <--registry>
<--username> <--password-stdin> [-h|--help]
```

## DESCRIPTION

Set credentials for a container registry

## OPTIONS

`--registry <REGISTRY>`

Registry hostname (e.g. nvcr.io)

`--username <USERNAME>`

Registry username

`--password-stdin`

Read the registry password or API key from standard input; it is never
accepted in command arguments

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
read -r -s -p 'Registry token: ' registry_token; printf '\n'
printf '%s' "$registry_token" | nico-admin-cli credential registry set --registry nvcr.io --username '$oauthtoken' --password-stdin
unset registry_token
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
