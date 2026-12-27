# `nico-admin-cli credential firmware-access-token set`

*[Hardware commands](../../hardware.md) › [credential](./credential.md) › [firmware-access-token](./credential-firmware-access-token.md) › **set***

## NAME

nico-admin-cli-credential-firmware-access-token-set - Set or rotate a
firmware artifact access token

## SYNOPSIS

```text
nico-admin-cli credential firmware-access-token set <--name>
<--token-file> [-h|--help]
```

## DESCRIPTION

Set or rotate a firmware artifact access token

## OPTIONS

`--name <NAME>`

Non-secret credential name

`--token-file <TOKEN_FILE>`

File containing the token, or '-' to read standard input

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli credential firmware-access-token set --name repository-a --token-file ./firmware-token.txt
cat ./firmware-token.txt | nico-admin-cli credential firmware-access-token set --name repository-a --token-file -
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
