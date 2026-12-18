# `nico-admin-cli os-image update`

*[Tenant commands](../../tenant.md) › [os-image](./os-image.md) › **update***

## NAME

nico-admin-cli-os-image-update - Update the authentication details or
name and description for an OS image.

## SYNOPSIS

```text
nico-admin-cli os-image update <-i|--id>
[-n|--name] [-d|--description]
[-y|--auth-type] [-p|--auth-token]
[-h|--help]
```

## DESCRIPTION

Update the authentication details or name and description for an OS
image.

## OPTIONS

`-i, --id <ID>`

uuid of the OS image to update.

`-n, --name <NAME>`

Optional, name of the OS image entry.

`-d, --description <DESCRIPTION>`

Optional, description of the OS image entry.

`-y, --auth-type <AUTH_TYPE>`

Optional, Authentication type, usually Bearer.

`-p, --auth-token <AUTH_TOKEN>`

Optional, Authentication token, usually in base64.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli os-image update --id 12345678-1234-5678-90ab-cdef01234567 --name ubuntu-22.04 --description "Ubuntu 22.04 base"
nico-admin-cli os-image update --id 12345678-1234-5678-90ab-cdef01234567 --auth-type Bearer --auth-token <token>
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
