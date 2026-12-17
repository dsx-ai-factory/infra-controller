# `nico-admin-cli browse ufm`

*[Hardware commands](../../hardware.md) › [browse](./browse.md) › **ufm***

## NAME

nico-admin-cli-browse-ufm - Browse a UFM fabric via the API server

## SYNOPSIS

```text
nico-admin-cli browse ufm <--fabric-id> <--path>
[-h|--help]
```

## DESCRIPTION

Browse a UFM fabric via the API server

## OPTIONS

`--fabric-id <FABRIC_ID>`

UFM fabric ID

`--path <PATH>`

Path to browse within the fabric

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli browse ufm --fabric-id default --path /ufmRest/resources/systems
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
