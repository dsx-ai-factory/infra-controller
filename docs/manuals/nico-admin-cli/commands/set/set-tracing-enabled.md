# `nico-admin-cli set tracing-enabled`

*[Hardware commands](../../hardware.md) › [set](./set.md) › **tracing-enabled***

## NAME

nico-admin-cli-set-tracing-enabled - Configure whether trace/span
information is sent to an OTLP endpoint like Tempo

## SYNOPSIS

```text
nico-admin-cli set tracing-enabled [-h|--help]
<true|false>
```

## DESCRIPTION

Configure whether trace/span information is sent to an OTLP endpoint
like Tempo

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

`<true|false>`

*Possible values:*

- true

- false

## Examples

```sh
nico-admin-cli set tracing-enabled true
nico-admin-cli set tracing-enabled false
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
