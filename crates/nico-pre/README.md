# nico-pre

Pre-flight checks an Infrastructure Provider runs at each stage of a NICo deployment. One
binary with one subcommand per stage (`nico-pre config`, or `nico-pre-config` through a
hard link or copy of that name).

Terms:

- **site-def.yaml**: the one file the provider writes for the tool. It states the decisions,
  where the NICo configuration files live, and the plan values the checks compare them with.
- **register**: the decision register compiled into the binary (`register/`): every decision a
  site has to make, its options, the recommended one and the code's default when the files are silent. `decisions:` in site-def.yaml answers it.
  Beside it, `register/sizing.yaml` is the sizing table the control-plane check judges by
  (`config --sizing-table <file>` uses another one without a rebuild), and
  `register/toml-keys/<release>.yaml` lists the Core TOML's top-level keys per release, with
  types and deprecations, for `config.toml.keys`.
- **checklist**: the checks of one stage; one subcommand each: `config`, `build`, `stage`,
  `host`, `fabric`, `platform`, `install`, `ingest`. A checklist is a table in
  `src/checklists/<name>.rs`.
- **check**: one entry of a checklist and one row of its output: expected value,
  observed value, ✓ ⚠ ✗, a fix. Developers add checks to a checklist, or a new checklist.
- **gate**: the site-def.yaml checks every subcommand runs before its checklist (`validate`
  runs only these).
- **registry**: wherever `NICO_IMAGE_REGISTRY` points, `nvcr.io` (NGC) or a registry the
  provider runs; **provider-run registry** is the latter only, never shortened to "local".

Provider-facing design: the `nico-pre` guide in the documentation tree (issue #4053). This
crate is the foundation: the site-definition schema, the decision register compiled in
(`register/`), the gate, the row and result model, output, and the checklist skeleton.

```bash
(set -o noclobber; cargo run -q -p nico-pre -- site-def --template > site-def.yaml)   # a new site definition to fill in: every key with its meaning, REQUIRED where a value is due; the subshell's noclobber refuses to overwrite one that exists
(set -o noclobber; cargo run -q -p nico-pre -- site-def --template --site-def site-def.yaml > site-def.refreshed.yaml)   # an existing file's values carried into a fresh template, written beside it to inspect before replacing the original; a failed run leaves an empty file to delete before retrying
cargo run -q -p nico-pre -- site-def --fill site-def.yaml   # experimental: answer every REQUIRED and every decision at the prompt, saved as you go (a file that does not exist is created only after you answer y); Enter takes a decision's recommended option, s leaves a key for later (an unpinned decision is read from the collaterals); validate is the separate step
cargo run -q -p nico-pre -- decisions   # print the register: every decision, its options and default
cargo run -q -p nico-pre -- checks                          # every check by id, implemented or not; --format md writes CHECKS.md
cargo run -q -p nico-pre -- decisions --template   # print a decisions: section for site-def.yaml, to fill in
cargo run -q -p nico-pre -- validate --site-def crates/nico-pre/examples/site-def.yaml   # the gate alone: site-def.yaml checks, no checklist
cargo run -q -p nico-pre -- config --site-def crates/nico-pre/examples/site-def.yaml   # a pre-flight run: the gate, then the config checklist
cargo run -q -p nico-pre -- config --site-def crates/nico-pre/examples/site-def.yaml --show-derived   # instead of the checks: what they compute from the site definition (each controller's ASN, loopback and control-plane /31, the pools, the segments, the service VIPs); -o json for a map
cargo run -q -p nico-pre -- run root@10.10.248.21 -- hostname   # one command on another host over ssh, as the checklists run theirs; see "How nico-pre uses SSH"
```

The site-definition schema is documented key by key in [`SITE-DEF.md`](SITE-DEF.md).
`examples/site-def.yaml` is the illustrative sample, with the collaterals it names beside it under
`examples/` (no config check fails on them). The register compiled in under `register/` is the
source of truth for the decisions, their options and the rules between them; edit it in the same
PR as the checks that read it.

## Building and installing the binary

`cargo run` above builds and runs `target/debug/nico-pre` at the workspace root; with
`--release` the binary is `target/release/nico-pre`. It is an ordinary executable: nothing of
Rust is needed where it runs, and every dependency is pure Rust, so it links only the C
library of its platform. Two conditions for copying it to a staging host:

- **Same operating system and architecture.** A macOS build does not run on Linux; build
  Linux x86_64 or aarch64 for a provider host.
- **glibc on the target at least as new as on the builder.** On a Linux x86_64 machine with
  the Rust toolchain, `cargo build -p nico-pre --release` is enough when the target's glibc is
  not older than the builder's. Otherwise, and always from macOS, build inside the repository's
  Linux build container. This needs Docker and `cargo-make` installed; the first command builds
  the `carbide-build-x86_64` image from `dev/docker/Dockerfile.build-container-x86_64` (slow on
  Apple Silicon, once), the second runs Cargo inside it with the repository and your Cargo home
  mounted, which is all `cargo-docker` means. On Apple Silicon export the platform first: the
  base image is multi-architecture and Docker would otherwise pick arm64 and produce an aarch64
  binary.

  ```bash
  export DOCKER_DEFAULT_PLATFORM=linux/amd64
  ```

  ```bash
  cargo make build-cargo-docker-image
  ```

  ```bash
  cargo make cargo-docker -- build -p nico-pre --release
  ```

  The result is `target/release/nico-pre`, a Linux x86_64 binary; copy it with `scp` and run
  it from any directory.

A statically linked binary per architecture, released at the NICo tag, is the goal of the
epic (issue #4053) and removes the glibc condition; that is release-pipeline work tracked in
its CI sub-issue (#9072). Until then the container build is the supported way to produce a
binary for a provider host.

## How nico-pre uses SSH

A check that has to look at another host (a site controller, a control-plane DPU, a cluster node) runs a command there through the system `ssh`. The tool does not reach hosts
itself: how a host is reached is the business of your `ssh` configuration.

This section describes the runner that such checks use. The checklist subcommands take `--ssh-config`
and `--ssh-timeout` for it, and `nico-pre run` runs one command through it.

**What the tool does.** For each command it adds these options to the `ssh` command line, so a
check never waits for a person: `-o BatchMode=yes`, `-o ConnectTimeout=10` (by default),
`-o ServerAliveInterval=15`, `-o ServerAliveCountMax=3` and `-T`; when it sends the command input, also
`-o StdinNull=no`, so a `StdinNull yes` in your `ssh_config` cannot discard it. The option exists
from OpenSSH 8.7, so the tool reads the version from `ssh -V` first and adds it only for 8.7 or
later; an older `ssh` cannot have it in a config file, and nothing is passed to it. The tool passes
no `IgnoreUnknown`, so the one in your own `ssh_config` applies. It puts `--` before the
destination.
The exceptions are a host that wants a password and a host whose key is not known, which the tool
asks about (below). It never reads or changes `ssh_config`, changes `known_hosts` only to add a
key you said to trust, and it returns the exact command
line it ran, which holds no secret sent on stdin (the command's own arguments are printed as given, so
do not pass a secret as an argument), so a check can show it. A command that ran and failed is
reported with its status. `ssh` ending with status 255 (no route, refused, authentication, an untrusted
host key) means the command could not run, which is a different result from a failed check.
`ssh` also ends with 255 when the remote command does, so the remote shell is given the command
as the arguments of a short `sh -c` script, which runs it as a program (a command named `time` or
`!` is not read as shell syntax) and writes its status on the last line of stderr, which the tool
removes from the output. A status with that line is the command's own, 255 included, and is reported
with its output. A program that is not installed on the remote host ends its shell with 127, which is also what
a program that exits 127 reports, so the two are not told apart: the result is the command's
failure (exit 2 of `nico-pre run`), not "could not run" (exit 3). A status without it is never taken as the command's, whatever the number: `ssh`
failed, or the host ran something else (a forced command in the key, no `sh`, an `ssh` that went to
the background, a hop without `ssh`), and the result is "could not run" with `ssh`'s message.
A secret that the site definition names with `{from: env}` or `{from: file}` is read when a
check needs it, and the runner sends it to a command on its standard input, never in an argument,
and drops the variable that held it from the environment of `ssh`. What the remote command prints
is passed on as it is, so use commands that do not print their input.
`{from: vault}` is not read by the tool.

**What you prepare.** Because nothing waits for a person except a password (below), three things
must already work when you run a checklist, from the host you run it on:

1. **Authentication without typing**, except a password. A key in `ssh-agent`, an unencrypted key
   file, or a current Teleport login. A key passphrase cannot be entered.
2. **Known host keys**, or someone to ask. The tool asks you to trust a host key it does not know
   (below); with no terminal and no `--accept-new-host-keys` it fails with the host's fingerprint
   and what to do. Connecting to the host once by hand also works. The tool does not weaken host
   key checking.
3. **No interactive step on a jump host**, such as a one-time code asked on every connection.

The account you log in as on each host the command runs on (the destination and every `--via`
host) must also use a POSIX-compatible login shell, such as `sh` or `bash`. `ssh` hands the command
to that shell, and the tool quotes it for a POSIX shell: with `fish`, for instance, two consecutive
backslashes inside a single-quoted word become one, and the command runs with a different value
than the one given.

**Jump hosts and Teleport.** Put them in `ssh_config`, as for any `ssh` use. A jump host that
all control-plane DPU addresses go through:

```text
Host 10.10.248.*
    User root
    ProxyJump bastion.example.net
```

For Teleport, run `tsh login`, then add to your `~/.ssh/config` the entries that Teleport's
`tsh config` command prints. Short-lived Teleport certificates expire, and a failure that
mentions a permission or a certificate gets a hint to log in again.

`ControlMaster auto` and `ControlPersist 60s` in `ssh_config`, with a `ControlPath` such as
`~/.ssh/cm-%C` in a directory only you can write to, make a checklist that runs many commands on
one host faster. Without a `ControlPath` there is no socket to reuse. The tool does not set any of
them, so your own choice stands.

**A host that accepts only a password** (a control-plane node, a controller that allows no keys, a
DPU's OOB address). The tool tries the host without a password first, as above. When the host
answers that it wants one (`Permission denied (publickey,password)`, or `keyboard-interactive`),
the tool asks for it and connects once more with it. Nothing goes in the site definition or in
`ssh_config`: the host is named as for any other, usually a `Host` alias with a `ProxyJump`.
The password comes from, in this order:

1. **What this run already has for the host.** A password is asked for once per host and kept in
   memory until the run ends. It is written to disk only for the one `ssh` that needs it, as
   described under the prompt rules below: a file only you can read, in a private directory, for
   the length of that connection.
2. **The host's variable**, for a run nobody attends. The name is `NICO_PRE_SSH_PASSWORD_` and the
   host exactly as the tool gives it to `ssh` (the value in the site definition), upper-cased, with
   every character that is not a letter or a digit written as `_`: `control22` is
   `NICO_PRE_SSH_PASSWORD_CONTROL22`, `7.243.86.129` is `NICO_PRE_SSH_PASSWORD_7_243_86_129`, and
   `nicouser@bmc-a.site1` is `NICO_PRE_SSH_PASSWORD_NICOUSER_BMC_A_SITE1`. Set it for the one command
   (`env NICO_PRE_SSH_PASSWORD_CONTROL22=... nico-pre ...` puts the password in your shell history,
   so read it from a file or a password manager instead). The tool removes these variables from the
   environment of every program it starts.
3. **A prompt on the terminal**, `Password for control22:`, with what you type hidden. It is
   written to the terminal, not to standard output, so a JSON report is not touched. When the user
   of the host is the same as for a host typed before, pressing Enter takes that password. With no
   terminal and no variable the check reports that the host wants a password and names the variable
   that would serve.

A password the host refuses is dropped and asked for once more at once, for a typing mistake
(`Password for control22 (the last one was not accepted):`). A second refusal is reported on the
terminal ("was not accepted") and the host is not asked about again in the run: its checks report
that the password was not accepted. A value from the host's variable that the host refuses is not
retried. A BMC or an OOB controller may lock the account after a few failures, so a run tries a
password for a host twice at most. A host that stops offering a
password after one was accepted (it takes keys now) refuses at authentication, so no command ran:
the password is dropped without counting as refused, and the command goes on as for a host never
tried, with your own key first.

It needs OpenSSH 8.4 or later on the host you run the tool on (older versions ask on the terminal
whatever they are told, and the check reports why it did not ask). It answers only the password
prompt of the host the tool connects to, and only once: a key passphrase, a one-time code, a
password to change and the prompt of a jump host are not answered, so those still fail as in "What
you prepare" (an unknown host key is asked about before the password, as below). Once a refusal has
said which methods the host offers, the connection is held to one (`password` when it is listed,
else `keyboard-interactive`), so a host that offers both gets one submission of a wrong password,
not two, and no empty second answer that an account could count as a failure. The password is given to `ssh` in a plain-text file only you can read (mode 0600, in a
private directory of the system's temporary directory made for that one `ssh`), which the helper
`ssh` starts deletes as it reads it and the tool removes after the connection. If the tool is
killed (`kill -9`, a power loss) before either happens, that file can stay in the temporary
directory until it is cleaned; remove any `nico-pre-askpass-*` directory you find there. It is
never in an argument, so not in the process list, and not in the environment of `ssh`, which holds
only the file's path, so a `SendEnv` in your configuration cannot forward it. It applies to the host
the tool connects to: a password for a jump host in `ProxyJump`, and for the later hops of a command
that goes through several hosts, is not handled; a refusal or a host key that names another host
than the first one is reported as it is, and neither the first host's password nor trust for its
key is asked for it. A host reached through a `ProxyJump` is answered only for its own login
(`user@host` in the prompt): with OpenSSH 8.4 a keyboard-interactive prompt names no login, so
that case needs 8.5 or later, and a jump host with the same login as the destination (the same
host and user on another port, which the prompt cannot tell apart) is refused. So is a
`ProxyCommand` that is `ssh` and logs in as the destination's login: the tool asks `ssh -G` about the
command's own arguments (without `-W`), so OpenSSH decides the user and the host, and refuses when
they cannot be told, which includes a command written with shell syntax (a variable, quotes, a
substitution, a glob, `~`) that a shell would read differently. A `ProxyCommand` that is a proxy
program known to ask no password of its own (`tsh`, `nc`, `ncat`, `netcat`, `socat`, `corkscrew`,
`connect`) is passed, unless it is told to start a program: a `socat` address of type `EXEC`,
`SYSTEM` or `SHELL`, or an `ncat` option `-e`, `-c`, `--exec`, `--sh-exec` or `--lua-exec`. `nc`
and `netcat` may be any of several programs that read their options differently, so any option of
theirs that holds `e` or `c` is refused. Such a command, any other program, and any wrapper such
as `env ssh` or `sudo ssh`, is refused, since it may run `ssh` itself. Two
hosts whose names make the same `NICO_PRE_SSH_PASSWORD_` variable do not share its password: the
first gets it, and the second is told and asked.

**A host whose key is not known.** The first connection fails with "Host key verification failed".
The tool then reads the host's key with a connection that authenticates nothing and runs nothing
(`ssh -N`, with checking off and the key written to a private file, using the same `--ssh-config`
so a jump host applies), shows its fingerprint and asks:

```text
The host key of control22 is not known (ED25519 SHA256:...).
Trust it and add it to known_hosts? [y/N, a = yes for every host left in this run]
```

`y` adds exactly the key that was shown to the first file of `UserKnownHostsFile` (what `ssh -G`
reports; `~/.ssh/known_hosts` by default), created private if it does not exist, so later runs and
plain `ssh` trust it too, and the command then runs. A key recorded for the host in the meantime in
that file or in `known_hosts2` is kept: the same key needs no append, and a different one stops
the run with an error, as does a host name `ssh -G` cannot give. The look and the write are under
a lock file beside `known_hosts` (`known_hosts.nico-pre.lock`) that other `nico-pre` runs honour;
plain `ssh` does not. `a` does the same and trusts every host left in
this run without asking, printing each fingerprint as it goes. Anything else refuses the host: its
checks fail, and it is not asked about again in the run. The question is written to the terminal,
not to standard output. Compare the fingerprint with one you trust before you answer where you can;
trusting a key on first sight protects you only if the network was clean at that moment.

`--accept-new-host-keys` answers yes without asking, for a run nobody attends: each new key is added
to `known_hosts` and its fingerprint printed on standard error. With no terminal and no flag, nothing
is trusted. A key that has *changed* is never offered, with or without the flag: the check fails,
and you look into why before changing `known_hosts` yourself.

**Options.** `--ssh-config <FILE>` runs the command with that `ssh` config (`ssh -F`) instead of
your own, so a site's jump-host entries can live in a file of their own. `--ssh-timeout <SECS>`
sets `ConnectTimeout` (default 10). `--accept-new-host-keys` is described above. The tool only
passes the first two on; it does not read the file.

**Trying it by hand.** `nico-pre run` runs one command on a host through the same runner, so you
can check that your `ssh` setup works before a checklist depends on it:

```bash
nico-pre run root@10.10.248.21 -- hostname
nico-pre run --via cp1 root@10.10.248.21 -- sudo crictl ps --name doca-hbn -q
nico-pre run --ssh-config site.ssh_config probe-host --stdin-env BMC_CURL_CONFIG -- curl -sk --config - https://10.0.0.5/redfish/v1
```

The remote command's stdout and stderr come out byte for byte, text or not, so the output can be piped and binary output (`cat file.gz`) survives. What the
tool says (the `ssh` command line that ran, the exit status, why it could not run) goes to
stderr, starting `nico-pre:`. Exit 0: the command ran and succeeded. Exit 2: it ran and failed.
Exit 3: it could not run (`ssh` failed, a timeout, an unreadable secret) or its output could not be written here (a full disk, a closed pipe). `--stdin-env NAME` and
`--stdin-file PATH` send a secret to the command on standard input (a file must hold UTF-8 text, not empty once one trailing newline is dropped); the tool does not put it in an
argument or print it, but it passes on whatever the command prints, which includes its input if it
echoes it. `--timeout SECS` bounds the wait (default 30, at most 86400: a longer time is the same as a day): at that point the local `ssh` is stopped,
and the remote command may keep running. The version check that precedes a run with input is
within it.

`curl --config -` reads a curl configuration from standard input, not a bare password, so the
variable in the last example holds a configuration, for example the one line
`user = "admin:<password>"`. `-k` turns off certificate checking, which BMC certificates often
need; combined with a password it sends the credential to whatever answers at that address, so use
it from a host on a trusted management network.

Each of stdout and stderr is kept up to 4 MiB. Past that the output is cut, a note goes to
stderr, and the exit status is still the command's own: a script that needs the whole output
should check stderr for the note. Commands run without a terminal (`ssh -T`), whatever
`RequestTTY` says in your `ssh_config`.

**Hosts behind other hosts.** Prefer `ProxyJump` in `ssh_config` where the tool's own host can
reach the target through the jump host: one connection, your keys, no extra quoting. When a
command has to run from the intermediate host itself (a controller that holds the keys to its
DPUs, a host that alone can reach the BMC network), a check names the hops in order and the
tool nests one `ssh` inside the other, quoting the command once per hop. The intermediate host uses
its own `ssh` configuration and keys, so `--ssh-config` applies to the first hop only, and the
three prerequisites above must hold on each host for the next. With `--via`, a secret sent on
standard input passes through every intermediate host in plaintext, each handing it to the next
`ssh`; `StdinNull=no` is not added on those hops, since the version of the `ssh` there is not known, so a
`StdinNull yes` in an intermediate host's config discards the input; with `ProxyJump` the jump host only forwards the encrypted connection. Send a secret through
`--via` only when each intermediate host is trusted with it. A failure on an inner hop reaches the
tool as the first `ssh` ending with 255, or without the command's report if the hop has no `ssh`,
with the failing host named in its message. A BMC is
not an `ssh` target: a check reaches its Redfish service by running `curl` on the host that can
reach it, with the credentials on standard input.

## The fabric checklist by stage of the bring-up

`nico-pre fabric` is the control-plane fabric: its checks run from the site controllers, their DPUs
and `kubectl`, over SSH to each controller's `hostName` and each DPU's `dpuSsh`. `--scope` runs the
checks of one stage and reports the rest as deferred:

```bash
nico-pre fabric --site-def site.yaml --scope dpf-installed  # the DPF registry and cluster endpoint
nico-pre fabric --site-def site.yaml --scope core-installed # the DHCP server, its hook and the pods' nodes
nico-pre fabric --site-def site.yaml --scope all            # the whole table, the staged checks included
```

A run without a scope runs the checks of no stage. The checks that need a host inside a segment
NICo manages are not in `fabric`; they are `ingest` checks (see below).

- `dpf-installed` is for the window after `setup.sh` phase 5b (the DPF operator installed) and
  before Core (phase 6), for a site where the `dpf` decision is `Install`: `fabric.dpf.bfb-registry`
  (the BFB registry answers over HTTP) and `fabric.dpf.cluster-vip` (the endpoint the DPU cluster is
  joined at answers), both from the first site controller, which also reads the cluster with
  `kubectl`. Before phase 5b nothing holds the VIP and there is no `bfb-registry`, so these two
  cannot pass; a run without a scope leaves them out and reports
  `deferred: needs --scope dpf-installed (after setup.sh phase 5b, before Core)`.
- `core-installed` is for after `setup.sh` phase 6, with Core deployed: `fabric.dhcp.api-path`
  and `fabric.dhcp.api-placement`. For the first, the first site controller
  sends relayed DHCPDISCOVERs to `serviceVips.dhcp` with `python3`, in two steps. First one packet
  whose vendor class is not valid UTF-8: the NICo DHCP hook rejects it at once, before it calls the
  API, and a new log line in the `nico-dhcp` pod (read with `kubectl` on a site controller) shows it
  reached the server; a packet that leaves no line is reported and goes no further. Then two packets
  with a relay address no NICo segment has (`192.0.2.1`): the NICo API refuses them and nothing is
  allocated. A gRPC status from the API in the log means the hook reached it; a transport, TLS or
  timeout error, or no line within the hook's own timeouts, means it did not. The two steps tell a
  packet that never reached the DHCP server from a hook that cannot reach the API. The check does
  not show that a segment's own relay is configured (that needs a packet from inside the segment,
  or the switch), and a controller that holds the VIP, or runs the DHCP pod, may send the packet
  without it leaving the node. The controller needs `python3` and a kubeconfig.

  `fabric.dhcp.api-placement` reads, with `kubectl` on a controller, the node of each `nico-dhcp`
  pod and each `nico-api` pod. A DHCP pod reaches the API through the `nico-api` Service; when
  every API pod runs on the node of the DHCP pod, that path never leaves the node, so
  `fabric.dhcp.api-path` cannot show a fault in the pod network between nodes. The check warns and
  prints the steps that put the pods on different nodes, with the real node and pod names: cordon
  the node, delete the API pod, wait for the new one, run both checks again, uncordon. It only
  reads; it never moves a pod, and the API restarts briefly when the operator follows the steps.

  A run without a scope reports the checks as
  `deferred: needs --scope core-installed (after setup.sh phase 6, with Core deployed)`.
- `all` runs every check, the `dpf-installed` and `core-installed` ones included, whatever the stage
  of the bring-up; a check that cannot pass yet fails or errors in its own result.
- Every check outside the scope is reported as `deferred: outside --scope <name>`. A check
  named with `--only` that the scope leaves out is an error that says so; run without `--scope`
  to include it (the `dpf-installed` and `core-installed` checks need their scope, or `--scope all`).
- `--only` runs the checks it names. The site definition's own checks run first, as for every run,
  and their results are shown only when they block the run.
- A check that runs from a site controller needs its tool there: `dig` for DNS, `python3` for NTP
  and the DHCP sender, `ping` for the MTU and `curl` for the registry checks. A check from a
  controller is the control plane's view: for DNS, NTP, the MTU and the registry it says what the
  controller sees, not what a host in a managed segment sees; those are `ingest` checks.

The checks that read a control-plane DPU (`fabric.default-route`, `fabric.bgp.sessions`,
`fabric.bgp.leaf-password`, `fabric.evpn.peering`, `fabric.evpn.route-targets`,
`fabric.bmc-segments.routes` and `fabric.uplinks.lldp`) need the DPU on the fabric.
`fabric.bmc-segments.gateway` and `fabric.vip.return-path` read each site controller over SSH to its
`hostName`; they need nothing placed in a segment. They read the DPU's OS over
`siteControllers[].dpuSsh`, as a user that can `sudo` `crictl` (FRR runs in the `doca-hbn`
container) and `lldpcli`, and a controller without `dpuSsh` is reported as deferred, not passed.
`fabric.dpu.hostname` runs first and reports a machine whose own hostname does not resolve, which
makes every `sudo` on it wait. With `no DPU` the FRR checks skip, since MetalLB peers with the ToRs,
and the LLDP check reads the controller itself over its `hostName`.

## Managed-host ingestion: what is validated

The BMC of a managed host and its DPU OOB port ask NICo's DHCP server for an address through the
relay on the gateway of their segment. Before any host is powered on, `nico-pre` checks the parts of
that path it can reach without a host in the segment, from the staging host, the site controllers
and their DPUs.

Checked:

- The NICo DHCP server answers on its VIP and its hook reaches the NICo API: `fabric.dhcp.api-path`
  (`--scope core-installed`).
- A DHCP request sent from the staging host to the gateway of each managed-host segment is
  forwarded to the DHCP server: `stage.dhcp.relay-path` (`--scope core-installed`), the forward
  leg of the path, provided the gateway forwards a request that arrives as a routed packet.
- The prefix of each managed-host BMC segment is aligned and disjoint from every other prefix
  (`config.consistency.prefixes`), and NICo's `deny_prefixes` covers it (`config.toml.rules`).
- Routing to and from the segments: every site controller reaches the gateway of each segment
  (`fabric.bmc-segments.gateway`), every control-plane DPU has a route covering each segment
  (`fabric.bmc-segments.routes`), and the reply from each service VIP, the DHCP VIP included,
  leaves each controller toward each segment by the planned next hop (`fabric.vip.return-path`).

Not checked:

- That each managed-host BMC segment is configured in NICo. The checks above compare the prefixes
  they find, but nothing requires a `[networks.*]` table in NICo's configuration for each segment.
- That a segment's DHCP relay is configured (helper address, Option 82, interfaces). A relay can be
  seen only from inside the segment or on the switch; the `ingest` checks `ingest.admin-data.dhcp-relay`
  and `ingest.mh-dpu-oob.dhcp-relay`, which would send a discover from a host in the segment and
  from a DPU's OOB network, are planned for v2.7.
- The path from the DHCP server back to a segment's gateway: `stage.dhcp.relay-path` sends
  nothing back to its sender. It also needs the gateway to forward a request that arrives as a
  routed packet; a relay configured per VLAN listens on its VLAN interface, not on the interfaces
  where routed traffic arrives. Such a relay cannot pass this check, whatever the state of the
  path, so the warning may be a false negative. That path can be checked only
  from a host in the segment.

## The stage checklist: checks from the staging host

`nico-pre stage` runs from the host `nico-pre` runs on, usually the staging host: that it can run
`setup.sh` and reach what the deployment needs. `--scope core-installed` selects the checks that
need Core deployed (after `setup.sh` phase 6); a run without it reports them as
`deferred: needs --scope core-installed (after setup.sh phase 6, with Core deployed)`, and
`--scope all` runs the whole table. `stage.reach.mh-oob-gateways` needs no Core: a run without a
scope runs it, and `--scope core-installed` includes it with the two checks that need Core.

`stage.dhcp.relay-path` sends from this host one client-style DHCPDISCOVER to the gateway of each
`managedHostBmc` segment, with a vendor class that is not valid UTF-8 so that nothing is
allocated; a new log line in the `nico-dhcp` pod shows that the gateway forwarded it to the DHCP
server. It tests a contract: the gateway of each managed-host segment is reachable from the host
`nico-pre` runs on, acts on a routed DHCP request addressed to it and forwards it to the DHCP
server with the segment's gateway as the relay address. A relay that acts only on requests arriving
on its VLAN interface cannot pass, whatever the state of the path. A pass is a positive validation:
every gateway forwarded the request and the forward path to a NICo DHCP pod works. It does not
show which destination address the relay used or verify the relay address. A gateway whose packet
leaves no line is reported as not validated, a warning that may be a false negative, not a site
failure: the gateway may not act on routed requests, or its path to the DHCP server is broken,
and the check cannot tell which.
Nothing is sent back, so the check does not show the path from the server to the gateway. This
host needs `python3`, and a controller a kubeconfig.

## The ingest checklist: checks from a vantage point

`fabric` is the control-plane fabric: its checks run from the site controllers, their DPUs and
`kubectl`. A check that needs a host inside a segment NICo manages is an `ingest` check, named
`ingest.<vantage>.<name>`, where the vantage is the scope that selects it. The staging host, the
control-plane hosts and the probes that send a packet to a gateway are not vantage points.

A run of `nico-pre ingest` without a scope runs the checks that need no host: the expected
machines, the credential sources and the BMC reach. The scoped checks are made on demand for a host
that is stuck during ingestion; a run without their scope reports each as `deferred: needs --scope
<name>`:

| Scope | Runs from | Priority |
| --- | --- | --- |
| `admin-data` | a managed host in the admin network, the network a host is in until a tenant has it | high |
| `admin-dpu-data` | the DPU of such a host | high |
| `mh-dpu-oob` | the DPU of a managed host, over its OOB network | medium |
| `mh-dpu-data` | the DPU of a managed host in a tenant network | low |
| `mh-data` | a managed host in a tenant network | not a priority: the tenant's OS may not allow it |

The checks of these scopes are registered in [`CHECKS.md`](CHECKS.md) and are planned for v2.7; none
is implemented. The host to test will be given on the command line, with `--host` (planned, below), as the address
the scope reaches: the host's own address for `admin-data` and `mh-data`, the DPU's OOB address for
the three DPU scopes.

### Planned: `--host`

The scoped checks of `ingest` test one host at a time, on demand, so the host is given on the command
line and not in the site definition (which describes the site, not an investigation). Not
implemented; the design:

- `nico-pre ingest --scope <vantage> --host <[user@]address> [--host ...]`. `--host` is repeatable
  and required with a scope; without a scope it is refused. Every check of the scope runs once per
  host.
- The address is what the scope reaches over SSH: the host's own address for `admin-data` and
  `mh-data`, the DPU's OOB address for `admin-dpu-data`, `mh-dpu-oob` and `mh-dpu-data`. A `user@`
  is optional and otherwise the `ssh` configuration's user applies, as for `nico-pre run`.
- A check keeps one result; its observed text names each host, as the `fabric` checks name each
  controller. A host that cannot be reached is an error for that host and does not stop the others.
- Passwords and host keys work as for the other checks: `NICO_PRE_SSH_PASSWORD_<DESTINATION>`, the
  prompt, `--accept-new-host-keys`. The host must be one SSH hop from where `nico-pre` runs.
- The inputs the checks compare with (segments, VIPs, ports) come from the site definition as they
  do now; no per-host value is stored in it.

## Writing a check

A checklist is a table in `src/checklists/<name>.rs`; each entry is one check, one entry of the
output and one task for a coder. The harness (`src/harness.rs`) runs the table, times each check, turns
an error or a panic into a `!` row for that check alone, honours `--only`/`--skip`, prints, and
writes the result file. To land a check:

1. Find its entry in the table (registered as `run: None`, shown as ⚠ "not implemented yet")
   or add one: a stable id `<checklist>.<area>.<name>`, the expected value as the row prints
   it, and `detail`, a description for the catalogue: what it reads and what it reports.
   Registered entries carry one from the design; it is a starting point, not a contract.
2. Write `fn <name>(ctx: &Ctx) -> eyre::Result<Outcome>` in the same file. `ctx.sd` is the site
   definition, `ctx.resolve(path)` a collateral path, `ctx.decided(id, option)` a decision.
   Return `Pass(observed)`, `Warn { observed, fix }`, `Fail { observed, fix }` or `Skip(why)`
   when a decision rules the check out. Use `?` for anything that stops the check from running;
   never panic on site data.
3. Point the entry at it and add a test next to it against the fitting fixture (the example
   collaterals, a bmc-mock profile, a kind cluster): the passing case and one case per
   failure or warning the check reports.
4. Regenerate the catalogue: `cargo run -q -p nico-pre -- checks --format md > crates/nico-pre/CHECKS.md`.
   CHECKS.md is a rendering of the tables, never edited by hand; a test fails while it is stale.

`config.segments.admin` in `src/checklists/config.rs` is the worked example;
[`how-to-add-checks.md`](how-to-add-checks.md) walks through it: where the code goes, what the
context injects, what to return, how to test.

Exit codes: 0 every check passed; 1 warnings only; 2 at least one check blocks; 3 the tool could
not run a check, or the site definition failed the gate.
