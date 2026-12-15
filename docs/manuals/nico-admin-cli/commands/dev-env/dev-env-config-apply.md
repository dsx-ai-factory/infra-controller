# `nico-admin-cli dev-env config apply`

*[Admin commands](../../admin.md) › [dev-env](./dev-env.md) › [config](./dev-env-config.md) › **apply***

## NAME

nico-admin-cli-dev-env-config-apply - Apply devenv config

## SYNOPSIS

```text
nico-admin-cli dev-env config apply <-m|--mode>
[-h|--help] <PATH>
```

## DESCRIPTION

Apply devenv config

## OPTIONS

`-m, --mode <MODE>`

VPC prefix, tenant network segment, or HostInband segment?

*Possible values:*

> - network-segment
>
> - vpc-prefix
>
> - host-inband-segment: Flat VPC plus HostInband segment for hosts with
>   no DPU

`-h, --help`

Print help (see a summary with '-h')

`<PATH>`

Path to devenv config file. Usually this is in forged repo at
envs/local-dev/site/site-controller/files/generated/devenv_config.toml

## Examples

```sh
nico-admin-cli dev-env config apply ./devenv_config.toml --mode network-segment
nico-admin-cli dev-env config apply ./devenv_config.toml --mode vpc-prefix
```

---

**Related:** [Admin commands](../../admin.md) · [CLI reference index](../../README.md)
