# `nico-admin-cli generate-shell-complete`

*[Admin commands](../../admin.md) › **generate-shell-complete***

## NAME

nico-admin-cli-generate-shell-complete - Generate shell autocomplete.
Source the output of this command: `source <(nico-admin-cli
generate-shell-complete bash)`

## SYNOPSIS

```text
nico-admin-cli generate-shell-complete [-h|--help]
<subcommands>
```

## DESCRIPTION

Generate shell autocomplete. Source the output of this command: `source
<(nico-admin-cli generate-shell-complete bash)`

## OPTIONS

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
source <(nico-admin-cli generate-shell-complete bash)
source <(nico-admin-cli generate-shell-complete zsh)
nico-admin-cli generate-shell-complete zsh > ~/.zfunc/_nico-admin-cli && echo 'compdef _nico-admin-cli carbide-admin-cli forge-admin-cli' >> ~/.zshrc
nico-admin-cli generate-shell-complete fish > ~/.config/fish/completions/nico-admin-cli.fish
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`bash`](./generate-shell-complete-bash.md) |  |
| [`fish`](./generate-shell-complete-fish.md) |  |
| [`zsh`](./generate-shell-complete-zsh.md) |  |

---

**Related:** [Admin commands](../../admin.md) · [CLI reference index](../../README.md)
