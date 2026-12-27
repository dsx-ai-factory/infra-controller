/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The command runner the checklists that look at other hosts share: run a command on this host
//! or, over the system `ssh`, on another one, with a timeout, and report what happened.
//!
//! Routing is `ssh`'s business. The target is an `ssh` destination, a `Host` alias or
//! `user@host`, and a jump host, Teleport or a dedicated config file is set up in `ssh_config`;
//! nothing here knows about them and nothing here reads or writes that file. The runner only
//! adds the options that keep its own connection from waiting on a person (`BatchMode`,
//! `ConnectTimeout`, keepalives), on the command line of each run.
//!
//! A host that accepts only a password is the one case where a person is waited on, and then only
//! as the runner decides, not `ssh`: the first connection fails, the message says the host wants
//! a password, and the runner connects once more with the password from [`crate::sshauth`]. The
//! password reaches `ssh` through `SSH_ASKPASS`, never in an argument.
//!
//! A command that has to be run from another host in turn (a site controller reached from the
//! staging host, then a DPU reached from the controller) goes through [`Runner::run_via`]. Prefer
//! `ProxyJump` in `ssh_config` where it can reach the host directly: one connection, the keys of
//! the host the tool runs on, and no second level of quoting. Hops nest when the command has to
//! run from the intermediate host's own network position, with that host's own keys and config.
//!
//! A command that ran and failed is an [`Output`] with its status. A command that could not run
//! is a [`RunError`]: the program is not installed, it timed out, or `ssh` itself failed to
//! connect or authenticate (exit status 255). A check reports the second kind as unable to run,
//! not as a failed check.
//!
//! `ssh` also ends with 255 when the remote command does, so a remote command is run as
//! `sh -c '"$@"; ...' sh <command>`: the remote shell runs the command word as a program (never as
//! shell syntax such as `time` or `!`) and reports the command's own status on the last line of
//! stderr, which the runner removes. A status with that report is the command's, a 255 included. A
//! status without it is not taken as the command's, whatever the number: `ssh` failed, or the
//! remote end ran something else (a forced command, no `sh`, an `ssh` that went to the
//! background), and the result is a [`RunError`] that carries `ssh`'s message.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use crate::secrets::Secret;
use crate::sshauth::{self, Credentials};

/// Where a command runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// On this host.
    Local,
    /// Over `ssh`: a `Host` alias from `ssh_config` or `user@host`.
    Ssh(String),
}

/// What a command that ran returned.
#[derive(Debug)]
pub(crate) struct Output {
    /// The exit status; `128 + n` for a command ended by signal `n`.
    pub(crate) status: i32,
    /// What the command wrote, byte for byte (up to the size limit): it need not be text.
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    /// Whether the output may be incomplete: a stream was cut at the runner's size limit, or was
    /// still held open, by a process the command left running, when the wait for it ended.
    pub(crate) truncated: bool,
    /// The command line that ran, for the evidence record. It holds no secret: a secret goes to
    /// the command on stdin, never in an argument.
    pub(crate) command_line: String,
}

#[allow(
    dead_code,
    reason = "the first check that reads a command's output as text calls them"
)]
impl Output {
    /// stdout as text, for a check that reads it: bytes that are not UTF-8 become U+FFFD.
    pub(crate) fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// stderr as text, for a diagnostic: bytes that are not UTF-8 become U+FFFD.
    pub(crate) fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Why a command could not run.
#[derive(Debug)]
pub(crate) enum RunError {
    /// The command line was empty, or the `ssh` destination is not one `ssh` would take as a host.
    Invalid(String),
    /// The program is not installed.
    NotFound { program: String },
    /// The program exists but did not start.
    Spawn {
        program: String,
        source: std::io::Error,
    },
    /// The command did not finish in time, and the local `ssh` was killed. Nothing is sent to the
    /// remote command, which may still be running.
    TimedOut {
        command_line: String,
        after: Duration,
    },
    /// `ssh` itself failed: no route, refused, authentication, or a host key it does not trust.
    Ssh { destination: String, stderr: String },
    /// `ssh` ended without the remote shell reporting the command's status, so the status is not
    /// the command's: it did not run as asked, or `ssh` returned before it finished.
    Unreported {
        destination: String,
        status: i32,
        stderr: String,
    },
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "{why}"),
            Self::NotFound { program } => write!(f, "`{program}` is not installed on this host"),
            Self::Spawn { program, source } => write!(f, "`{program}` did not start: {source}"),
            Self::TimedOut {
                command_line,
                after,
            } => write!(f, "`{command_line}` did not finish in {}s", after.as_secs()),
            Self::Ssh {
                destination,
                stderr,
            } => {
                match stderr.trim() {
                    "" => write!(f, "ssh to {destination} failed (it printed no message)")?,
                    why => write!(f, "ssh to {destination} failed: {why}")?,
                }
                // Short-lived Teleport certificates are the usual cause of an authentication
                // failure that works an hour later.
                let lower = stderr.to_ascii_lowercase();
                if lower.contains("permission denied") || lower.contains("certificate") {
                    write!(
                        f,
                        " (if the host is reached through Teleport, run `tsh login` first)"
                    )?;
                }
                Ok(())
            }
            Self::Unreported {
                destination,
                status,
                stderr,
            } => {
                write!(
                    f,
                    "ssh to {destination} ended with status {status} without the remote shell \
                     reporting the command's status, so the command may not have run as asked"
                )?;
                match stderr.trim() {
                    "" => Ok(()),
                    why => write!(f, ": {why}"),
                }
            }
        }
    }
}

impl std::error::Error for RunError {}

/// The `ssh` options every command that runs commands on other hosts takes.
#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct SshOptions {
    /// An `ssh` config file for the commands run on other hosts (`ssh -F`), instead of your own.
    /// The tool never reads or changes it. Used by `run`; no checklist runs commands on other
    /// hosts yet, so on a checklist it has no effect
    #[arg(long, value_name = "FILE")]
    pub(crate) ssh_config: Option<PathBuf>,
    /// Seconds `ssh` waits to connect to a host (its `ConnectTimeout`); default 10. Used by `run`,
    /// and by checklists once one runs commands on other hosts
    #[arg(long, value_name = "SECS")]
    pub(crate) ssh_timeout: Option<u32>,
    /// Trust the host key of a host that is not in `known_hosts` without asking: the key is added
    /// to `known_hosts` and its fingerprint printed. A key that changed is still refused. Without
    /// this the tool asks on the terminal, and fails where there is none
    #[arg(long)]
    pub(crate) accept_new_host_keys: bool,
}

impl SshOptions {
    /// The runner these options describe.
    pub(crate) fn runner(&self) -> Runner {
        Runner::from_options(
            self.ssh_config.clone(),
            self.ssh_timeout,
            self.accept_new_host_keys,
        )
    }
}

static SHARED: OnceLock<Runner> = OnceLock::new();

/// Sets the runner the checks use, from the command line. Set once, before a checklist runs; a
/// second call changes nothing.
pub(crate) fn configure(runner: Runner) {
    SHARED.set(runner).ok();
}

/// The runner a check uses: the one the command line configured, else the defaults. A test that
/// runs a whole check sets its own with [`with_test_runner`].
pub(crate) fn shared() -> Runner {
    #[cfg(test)]
    if let Some(runner) = TEST_RUNNER.with(|slot| slot.borrow().clone()) {
        return runner;
    }
    SHARED.get().cloned().unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    static TEST_RUNNER: std::cell::RefCell<Option<Runner>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with `runner` as [`shared`] on this thread, so a test of a check does not depend on the
/// one process-wide runner, which is set once.
#[cfg(test)]
pub(crate) fn with_test_runner<T>(runner: Runner, f: impl FnOnce() -> T) -> T {
    /// Clears the override when `f` returns or panics, so a failed test leaves nothing behind.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_RUNNER.with(|slot| *slot.borrow_mut() = None);
        }
    }
    TEST_RUNNER.with(|slot| *slot.borrow_mut() = Some(runner));
    let _reset = Reset;
    f()
}

/// The most of the output of a short `ssh` command (`-V`, `-G`) that is read.
const OUTPUT_CAP: usize = 64 * 1024;

/// The longest `ssh-keygen` may take to show a fingerprint or look a host up: it reads a file.
const KEYGEN_DEADLINE: Duration = Duration::from_secs(10);

/// The longest a command may be given: a day.
const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// The proxy programs a `ProxyCommand` may be that ask no password of their own: they carry bytes
/// to the host (Teleport's `tsh proxy ssh` authenticates by certificate). Any other program that
/// is not `ssh`, a wrapper such as `env` included, is refused, since it may run `ssh` itself.
const NON_AUTHENTICATING_PROXIES: &[&str] = &[
    "tsh",
    "nc",
    "ncat",
    "netcat",
    "socat",
    "corkscrew",
    "connect",
];

/// The `socat` address types that start a program (socat 1.8; 1.7 has `EXEC` and `SYSTEM`).
const SOCAT_PROGRAM_ADDRESSES: &[&str] = &["exec", "system", "shell"];

/// The `socat` options whose value is the next word when nothing is attached (socat 1.8.1.3): a
/// log name, a log or record file, a lock file, a size, a timeout or a signal set, never an
/// address.
const SOCAT_VALUE_OPTIONS: &[&str] =
    &["-lp", "-lf", "-r", "-R", "-L", "-W", "-b", "-t", "-T", "-S"];

/// The long options of `ncat` that start a program, `--lua-exec-internal` (not in its help)
/// included; GNU netcat's `--exec` is among them.
const NETCAT_PROGRAM_OPTIONS: &[&str] = &["exec", "sh-exec", "lua-exec", "lua-exec-internal"];

/// The long options of `ncat` that take a value (ncat 7.99, its unlisted ones included): without
/// `=`, the next word is that value, whatever it starts with.
const NETCAT_VALUE_OPTIONS: &[&str] = &[
    "exec",
    "sh-exec",
    "lua-exec",
    "lua-exec-internal",
    "nsock-engine",
    "max-conns",
    "delay",
    "output",
    "hex-dump",
    "idle-timeout",
    "source-port",
    "source",
    "wait",
    "proxy",
    "proxy-type",
    "proxy-auth",
    "proxy-dns",
    "allow",
    "allowfile",
    "deny",
    "denyfile",
    "ssl-cert",
    "ssl-key",
    "ssl-trustfile",
    "ssl-ciphers",
    "ssl-servername",
    "ssl-alpn",
];

/// The long options of `ncat` that take no value (ncat 7.99; `vsock` where it is built).
const NETCAT_FLAG_OPTIONS: &[&str] = &[
    "append-output",
    "broker",
    "chat",
    "crlf",
    "help",
    "keep-open",
    "listen",
    "no-shutdown",
    "nodns",
    "recv-only",
    "sctp",
    "send-only",
    "ssl",
    "ssl-verify",
    "talk",
    "telnet",
    "test",
    "udp",
    "unixsock",
    "verbose",
    "version",
    "vsock",
];

/// Whether `ncat` reads the word after the long option `--name` as its value: `name` is a value
/// option, or an abbreviation that only value options start with (ncat takes it as one of them, or
/// refuses it as ambiguous and runs nothing). An exact flag (`--ssl`), an abbreviation a flag also
/// starts with, and a name not known take no word, so the next word is still read.
fn netcat_takes_value(name: &str) -> bool {
    if NETCAT_FLAG_OPTIONS.contains(&name) {
        return false;
    }
    let starts = |options: &[&str]| options.iter().any(|o| o.starts_with(name));
    !name.is_empty() && starts(NETCAT_VALUE_OPTIONS) && !starts(NETCAT_FLAG_OPTIONS)
}

/// The short options of `ncat` that take a value (ncat 7.99; netcat-traditional's are the same
/// letters where it has them): the rest of the word, or the next word when nothing follows.
const NETCAT_VALUE_LETTERS: &str = "GgimopqswxX";

/// The short options of `ncat`, netcat-traditional and OpenBSD `nc` that take no value, so a
/// letter after them in one word (`-ve`) is an option of its own.
const NETCAT_FLAGS: &str = "46bCDdFhklNnrStUuvz";

/// Whether the arguments of a `ProxyCommand` whose program is a known proxy make it start another
/// program, which could be an `ssh` that asks for a password: a `socat` address (or either half
/// of a `!!` dual address) of a type that starts one, or an `ncat` exec option (`-e`, `-c`,
/// `--exec`, `--sh-exec`, `--lua-exec`, `--lua-exec-internal`, with the value attached or not, a
/// short one after flags that take no value, a long one by any prefix `getopt_long` accepts). The
/// words are read as `getopt` reads them: the value of an option that takes one, by its full
/// name or an abbreviation, is skipped even when it starts with `-` (`-o -events.log`,
/// `--out --`). A word is skipped only after an option known to take one, so an option not known
/// leaves the next word to be read, and a `--` does not end the reading: a word after it is a
/// host or a port, never an option that starts a program.
fn proxy_starts_program(program: &str, command: &str) -> bool {
    let mut args = command.split_whitespace().skip(1);
    match program {
        "socat" => {
            // The options come before the first address; the value of one that takes the next
            // word (`-lp system`) is not an address. Every other word is read as one.
            let mut words = args;
            let mut options = true;
            while let Some(word) = words.next() {
                if options && SOCAT_VALUE_OPTIONS.contains(&word) {
                    words.next();
                    continue;
                }
                if word == "-" || !word.starts_with('-') {
                    options = false;
                }
                let starts_program = word.split("!!").any(|address| {
                    let keyword = address.split([':', ',']).next().unwrap_or("");
                    SOCAT_PROGRAM_ADDRESSES
                        .iter()
                        .any(|t| t.eq_ignore_ascii_case(keyword))
                });
                if starts_program {
                    return true;
                }
            }
            false
        }
        // `nc` and `netcat` may be any of ncat, netcat-traditional, GNU netcat and OpenBSD `nc`,
        // which read their options differently (`-x` takes a value in one and not in another), so
        // no word is taken for a value: every option word is read, and one that holds `e` or `c`
        // anywhere is refused. OpenBSD `nc -c` (TLS) is refused with them.
        "nc" | "netcat" => args.any(|word| {
            if let Some(long) = word.strip_prefix("--") {
                let name = long.split('=').next().unwrap_or("");
                !name.is_empty() && NETCAT_PROGRAM_OPTIONS.iter().any(|o| o.starts_with(name))
            } else {
                word.strip_prefix('-')
                    .is_some_and(|cluster| cluster.contains(['e', 'c']))
            }
        }),
        "ncat" => {
            let mut words = args;
            while let Some(word) = words.next() {
                if let Some(long) = word.strip_prefix("--") {
                    let (name, attached) = long
                        .split_once('=')
                        .map_or((long, false), |(n, _)| (n, true));
                    if !name.is_empty()
                        && NETCAT_PROGRAM_OPTIONS.iter().any(|o| o.starts_with(name))
                    {
                        return true;
                    }
                    if !attached && netcat_takes_value(name) {
                        words.next();
                    }
                } else if let Some(cluster) = word.strip_prefix('-') {
                    for (at, c) in cluster.char_indices() {
                        if c == 'e' || c == 'c' {
                            return true;
                        }
                        if NETCAT_FLAGS.contains(c) {
                            continue;
                        }
                        // A value, attached or the next word; an option not known ends the
                        // word, and the next one is still read.
                        if NETCAT_VALUE_LETTERS.contains(c) && at + 1 == cluster.len() {
                            words.next();
                        }
                        break;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

/// The arguments of an `ssh` command line (a `ProxyCommand`) without `-W` and its value, for
/// `ssh -G` to resolve: the user and the host the command logs in as are then what OpenSSH makes
/// of them, with its own rules for `-l`, `-o User=` and a `user@` on the host, and not a copy of
/// those rules here. `-W` is the forwarding the command does, which `-G` has no need of.
fn proxy_command_args(command: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut words = command.split_whitespace().skip(1);
    while let Some(word) = words.next() {
        if word == "-W" {
            // Its value goes with it.
            words.next();
        } else if !word.starts_with("-W") {
            args.push(word.to_string());
        }
    }
    args
}

/// The login a resolved `ssh -G` output shows in a password prompt: `user@host`, the host key alias
/// in place of the host name where there is one. `None` when the output has no user or no host.
fn resolved_login(resolved: &str) -> Option<String> {
    let user = value_of(resolved, "user ")?;
    let host = value_of(resolved, "hostkeyalias ").or_else(|| value_of(resolved, "hostname "))?;
    Some(format!("{user}@{host}"))
}

/// One value of an `ssh -G` output, by its key with the trailing space.
fn value_of(resolved: &str, key: &str) -> Option<String> {
    resolved
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// What an `ssh-keygen` run came to.
enum Keygen {
    /// It succeeded, printing this.
    Output(String),
    /// It exited 1, as `-F` does for a host with no entry.
    NoMatch,
    /// It did not start, did not finish in time, or failed another way.
    Failed,
}

/// What one connection needs to answer a password prompt: the helper `ssh` starts, and the
/// password it prints.
struct PasswordAuth<'a> {
    helper: &'a Path,
    secret: &'a Secret,
    /// The login the password is for, as `user@host`, when `ssh -G` says: the helper answers no
    /// other prompt, a jump host's included.
    login: Option<String>,
}

/// Runs commands on a [`Target`]. Cheap to build; one per run of a checklist.
#[derive(Debug, Clone)]
pub(crate) struct Runner {
    timeout: Duration,
    connect_timeout_secs: u32,
    ssh_program: OsString,
    ssh_config: Option<PathBuf>,
    max_output: usize,
    env_remove: Vec<String>,
    /// Variables the child is given, set by tests only.
    extra_env: Vec<(String, String)>,
    /// Whether the local `ssh` has the `StdinNull` option, found out the first time it is needed.
    stdin_null: OnceLock<bool>,
    /// Whether the local `ssh` can be made to ask for a password through `SSH_ASKPASS` even on a
    /// terminal (`SSH_ASKPASS_REQUIRE`, OpenSSH 8.4 and later), found out the first time it is
    /// needed.
    askpass_force: OnceLock<bool>,
    /// The passwords of the hosts that want one. Shared by the clones of a runner, so a password
    /// asked for once is not asked for again.
    credentials: Arc<Credentials>,
    /// `ssh-keygen`, which prints the fingerprint of a host key the person is asked to trust.
    keygen_program: OsString,
    /// How long `ssh-keygen` may take, [`KEYGEN_DEADLINE`] unless a test says otherwise.
    keygen_deadline: Duration,
    /// Whether to trust the key of a host not in `known_hosts` without asking
    /// (`--accept-new-host-keys`).
    accept_new_host_keys: bool,
}

impl Default for Runner {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            connect_timeout_secs: 10,
            ssh_program: OsString::from("ssh"),
            ssh_config: None,
            max_output: 4 * 1024 * 1024,
            env_remove: Vec::new(),
            extra_env: Vec::new(),
            stdin_null: OnceLock::new(),
            askpass_force: OnceLock::new(),
            credentials: Arc::default(),
            keygen_program: OsString::from("ssh-keygen"),
            keygen_deadline: KEYGEN_DEADLINE,
            accept_new_host_keys: false,
        }
    }
}

impl Runner {
    /// How long one command may run, `ssh` connection included, at most [`MAX_TIMEOUT`]: a longer
    /// time is the same wait, and a deadline too far off to represent would panic.
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.min(MAX_TIMEOUT);
        self
    }

    /// The time one command may run.
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    /// An environment variable the child does not inherit: the one that holds a secret this run
    /// sends on stdin, which `ssh` would otherwise pass on (`SendEnv`) or log.
    pub(crate) fn without_env(mut self, name: &str) -> Self {
        self.env_remove.push(name.to_string());
        self
    }

    /// How long `ssh` may take to connect; its `ConnectTimeout`, in seconds.
    pub(crate) fn with_connect_timeout_secs(mut self, secs: u32) -> Self {
        self.connect_timeout_secs = secs;
        self
    }

    /// A config file for `ssh` to use instead of the user's own (`ssh -F`). The runner passes
    /// the path and never reads the file.
    pub(crate) fn with_ssh_config(mut self, path: PathBuf) -> Self {
        self.ssh_config = Some(path);
        self
    }

    /// How long `ssh` may take to connect, as set by `--ssh-timeout` (`ConnectTimeout`).
    pub(crate) fn connect_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.connect_timeout_secs))
    }

    /// The most each of stdout and stderr keeps; the rest is read and dropped.
    pub(crate) fn with_max_output(mut self, bytes: usize) -> Self {
        self.max_output = bytes;
        self
    }

    /// A variable the child gets, so a test does not depend on the environment it runs in.
    #[cfg(test)]
    pub(crate) fn with_env(mut self, name: &str, value: &str) -> Self {
        self.extra_env.push((name.to_string(), value.to_string()));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_ssh_program(mut self, program: impl Into<OsString>) -> Self {
        self.ssh_program = program.into();
        self
    }

    /// Trust the key of a host that is not in `known_hosts` without asking, and say so. A key that
    /// changed is still refused.
    pub(crate) fn with_accept_new_host_keys(mut self, accept: bool) -> Self {
        self.accept_new_host_keys = accept;
        self
    }

    /// How long `ssh-keygen` may take.
    #[cfg(test)]
    pub(crate) fn with_keygen_deadline(mut self, deadline: Duration) -> Self {
        self.keygen_deadline = deadline;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_ssh_keygen_program(mut self, program: impl Into<OsString>) -> Self {
        self.keygen_program = program.into();
        self
    }

    /// Where a test's passwords come from, instead of nowhere.
    #[cfg(test)]
    pub(crate) fn with_password_source(mut self, source: Arc<dyn sshauth::Source>) -> Self {
        self.credentials = Arc::new(Credentials::new(source));
        self
    }

    /// Runs `argv` on `target`, feeding `stdin` to it when given.
    pub(crate) fn run(
        &self,
        target: &Target,
        argv: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Output, RunError> {
        match target {
            Target::Local => self.run_command(target, argv, stdin, false),
            Target::Ssh(_) => {
                let wrapped = wrap_remote(argv)?;
                let words: Vec<&str> = wrapped.iter().map(String::as_str).collect();
                self.run_command(target, &words, stdin, true)
            }
        }
    }

    /// Runs the program `argv` names, as it is given. `expect_report` is whether the remote shell
    /// reports the command's status at the end of stderr, as [`wrap_remote`] has it do; a result
    /// without the report is then an error.
    ///
    /// Over `ssh` it first connects without waiting on a person. A host that wants a password is
    /// connected to once more with one, as [`sshauth`] says; a host this run has the password of
    /// is connected to with it at once. A password the host refuses is dropped and asked for once
    /// more, for a typing mistake; a second refusal is reported at once and the host is not asked
    /// about again in this run, since an account may lock after a few failures.
    fn run_command(
        &self,
        target: &Target,
        argv: &[&str],
        stdin: Option<&[u8]>,
        expect_report: bool,
    ) -> Result<Output, RunError> {
        let Target::Ssh(destination) = target else {
            return self.run_attempt(target, argv, stdin, expect_report, None);
        };
        if let Some(secret) = self.credentials.cached(destination) {
            let tried = self.run_with_password(target, argv, stdin, expect_report, &secret, false);
            // A host that has stopped offering a password (it takes keys now) refused at
            // authentication, so no command ran: forget the password and go on as for a host
            // never tried, with the operator's own key first.
            match &tried {
                Err(RunError::Ssh { stderr, .. })
                    if sshauth::password_no_longer_offered(stderr) =>
                {
                    self.credentials.unlearn(destination);
                }
                _ => return tried,
            }
        }
        let mut first = self.run_attempt(target, argv, stdin, expect_report, None);
        // A failure that names another host (the inner hop of a nested `ssh`) is that host's, not
        // the first hop's: it is returned as it is, and no host key or password is asked for it.
        let first_hop = self.first_hop_names(destination);
        if let Err(RunError::Ssh { stderr, .. }) = &first
            && !sshauth::attributable(stderr, &first_hop)
        {
            return first;
        }
        if let Err(RunError::Ssh { stderr, .. }) = &first {
            let with = |why: String| RunError::Ssh {
                destination: destination.clone(),
                stderr: format!("{}\n{why}", stderr.trim_end()),
            };
            if sshauth::changed_host_key(stderr) {
                return Err(with(format!(
                    "nico-pre: the host key of {destination} is not the one on record; look into \
                     why before changing known_hosts, this tool will not trust it"
                )));
            }
            if sshauth::unknown_host_key(stderr) {
                if let Err(why) = self.trust_host_key(destination) {
                    return Err(with(why));
                }
                first = self.run_attempt(target, argv, stdin, expect_report, None);
                if let Err(RunError::Ssh { stderr, .. }) = &first
                    && !sshauth::attributable(stderr, &first_hop)
                {
                    return first;
                }
            }
        }
        let stderr = match first {
            Err(RunError::Ssh { stderr, .. }) if sshauth::needs_password(&stderr) => stderr,
            other => return other,
        };
        if let Some(method) = sshauth::password_method(&stderr) {
            self.credentials.note_method(destination, method);
        }
        let ssh_failed = |why: String| RunError::Ssh {
            destination: destination.clone(),
            stderr: format!("{}\n{why}", stderr.trim_end()),
        };
        // A host whose password this run has already tried is not asked about again.
        if self.credentials.exhausted(destination) {
            return Err(ssh_failed(format!(
                "nico-pre: the password for {destination} was not accepted earlier in this run; \
                 it is not asked for again"
            )));
        }
        // Before a person is asked for what cannot be used.
        let deadline = Instant::now() + self.timeout;
        if !self.ssh_has_askpass_force(deadline) {
            return Err(ssh_failed(format!(
                "nico-pre: {destination} wants a password, and entering one needs OpenSSH 8.4 or \
                 later on this host"
            )));
        }
        let Some(secret) = self
            .credentials
            .obtain(destination, || self.ssh_user(destination))
        else {
            return Err(ssh_failed(format!(
                "nico-pre: {destination} wants a password: set {} or run on a terminal",
                sshauth::variable_for(destination)
            )));
        };
        self.run_with_password(target, argv, stdin, expect_report, &secret, false)
    }

    /// One connection that answers the password prompt with `secret`. `refreshed` is whether this
    /// command already refreshed the password method of the host once: a host whose methods keep
    /// changing is not followed any further, and its refusal is handled as any other.
    fn run_with_password(
        &self,
        target: &Target,
        argv: &[&str],
        stdin: Option<&[u8]>,
        expect_report: bool,
        secret: &Secret,
        refreshed: bool,
    ) -> Result<Output, RunError> {
        let Target::Ssh(destination) = target else {
            return self.run_attempt(target, argv, stdin, expect_report, None);
        };
        let ssh_failed = |why: String| RunError::Ssh {
            destination: destination.clone(),
            stderr: why,
        };
        // The helper is this program, started again by `ssh`.
        let Ok(helper) = std::env::current_exe() else {
            return Err(ssh_failed(
                "nico-pre: cannot tell where this program is, to give `ssh` the password"
                    .to_string(),
            ));
        };
        // A direct connection has one prompt, whatever its shape (OpenSSH 8.4 asks a
        // keyboard-interactive login as `Password:`). Through a jump host `ssh` starts another
        // `ssh` that prompts for the jump host's login with the same helper, so the helper answers
        // only the prompt of this login, and when that cannot be told it answers none.
        let login = if self.is_jumped(destination) {
            // OpenSSH 8.4 asks a keyboard-interactive login as a bare `Password:`, which cannot be
            // told from the jump host's own: it is not answered, and the person is told why.
            if self.credentials.method(destination) == Some("keyboard-interactive")
                && !self
                    .ssh_version(Instant::now() + self.timeout)
                    .iter()
                    .any(|text| openssh_at_least(text, (8, 5)))
            {
                return Err(ssh_failed(format!(
                    "nico-pre: {destination} is reached through another host and wants a \
                     keyboard-interactive password, which needs OpenSSH 8.5 or later on this host \
                     (older ones do not name the login in that prompt), or a direct connection"
                )));
            }
            match self.ssh_login(destination) {
                Some(login) if self.jump_shares_login(destination, &login) => {
                    return Err(ssh_failed(format!(
                        "nico-pre: the jump host of {destination} has, or may have, the same login \
                         ({login}) in ssh's password prompt as the destination, which cannot be \
                         told apart (the prompt has no port, and a ProxyCommand with shell syntax, \
                         a wrapper or a program that is not ssh or a known proxy is not read), so \
                         the password is not given"
                    )));
                }
                Some(login) => Some(login),
                None => {
                    return Err(ssh_failed(format!(
                        "nico-pre: {destination} is reached through another host and the login to \
                         answer for cannot be told from `ssh -G`, so the password is not given"
                    )));
                }
            }
        } else {
            None
        };
        let auth = PasswordAuth {
            helper: &helper,
            secret,
            login,
        };
        match self.run_attempt(target, argv, stdin, expect_report, Some(&auth)) {
            // A refusal that names another host is that host's (a jump host), not this password's.
            Err(RunError::Ssh { stderr, .. })
                if sshauth::needs_password(&stderr)
                    && sshauth::attributable(&stderr, &self.first_hop_names(destination)) =>
            {
                // The host offers another password method than the one this connection was held
                // to (it changed since): the password was not tried, so it is not refused. The
                // method is refreshed and the password tried again, once, since the next refusal
                // names the method that was held.
                if !refreshed
                    && let Some(offered) = sshauth::password_method(&stderr)
                    && self
                        .credentials
                        .method(destination)
                        .is_some_and(|held| held != offered)
                {
                    self.credentials.note_method(destination, offered);
                    return self.run_with_password(
                        target,
                        argv,
                        stdin,
                        expect_report,
                        secret,
                        true,
                    );
                }
                self.credentials.forget(destination);
                // A typing mistake: ask once more now, so this command gets its answer.
                if !self.credentials.exhausted(destination)
                    && let Some(again) = self
                        .credentials
                        .obtain(destination, || self.ssh_user(destination))
                {
                    return self.run_with_password(
                        target,
                        argv,
                        stdin,
                        expect_report,
                        &again,
                        refreshed,
                    );
                }
                eprintln!(
                    "nico-pre: the password for {destination} was not accepted; it is not asked \
                     for again in this run"
                );
                Err(ssh_failed(format!(
                    "{}\nnico-pre: the password for {destination} was not accepted; it is not \
                     asked for again in this run",
                    stderr.trim_end()
                )))
            }
            other => other,
        }
    }

    /// One run of the program, with `auth` to answer a password prompt where it is given.
    fn run_attempt(
        &self,
        target: &Target,
        argv: &[&str],
        stdin: Option<&[u8]>,
        expect_report: bool,
        auth: Option<&PasswordAuth<'_>>,
    ) -> Result<Output, RunError> {
        // One deadline for everything this run does, the `ssh -V` that may come first included.
        let started = Instant::now();
        let (program, args, destination) = self.command_for(
            target,
            argv,
            stdin.is_some(),
            started + self.timeout,
            auth.is_some(),
        )?;
        let command_line = display_command(&program, &args);

        // The `ssh -V` before it may have used the time: no client is started after the deadline.
        if started.elapsed() >= self.timeout {
            return Err(RunError::TimedOut {
                command_line,
                after: self.timeout,
            });
        }

        let mut command = Command::new(&program);
        self.set_env(&mut command);
        // The directory lives as long as the `ssh` it is for, and is removed with it.
        let _password_dir = if let Some(auth) = auth {
            let failed = |what: &str, e: std::io::Error| RunError::Ssh {
                destination: destination.clone().unwrap_or_default(),
                stderr: format!("nico-pre: cannot {what} for the password: {e}"),
            };
            let dir = sshauth::PrivateDir::with_purpose("askpass")
                .map_err(|e| failed("make a private directory", e))?;
            let file = sshauth::write_password_file(&dir, auth.secret.expose())
                .map_err(|e| failed("write the file", e))?;
            // For this one `ssh`: it starts the helper, which inherits these. The environment
            // holds where the password is, not the password: a `SendEnv` cannot forward it.
            command
                .env("SSH_ASKPASS", auth.helper)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env(sshauth::HELPER_FILE, &file);
            if let Some(login) = &auth.login {
                command.env(sshauth::HELPER_FOR, login);
            }
            Some(dir)
        } else {
            None
        };
        command
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = command.spawn().map_err(|source| {
            let program = program.to_string_lossy().into_owned();
            if source.kind() == std::io::ErrorKind::NotFound {
                RunError::NotFound { program }
            } else {
                RunError::Spawn { program, source }
            }
        })?;

        // Each stream is read on its own thread, so a command that fills one pipe while this
        // thread waits on the other, or on the exit, cannot stall.
        let stdout = read_capped(child.stdout.take(), self.max_output);
        let stderr = read_capped(child.stderr.take(), self.max_output);
        if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let bytes = bytes.to_vec();
            // A command that exits without reading its input closes the pipe: not an error.
            thread::spawn(move || {
                pipe.write_all(&bytes).ok();
            });
        }

        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(source) => {
                    return Err(RunError::Spawn {
                        program: program.to_string_lossy().into_owned(),
                        source,
                    });
                }
            }
            if started.elapsed() >= self.timeout {
                child.kill().ok();
                child.wait().ok();
                // The readers are not waited for: a process the command started may still hold
                // the pipes, and the timeout is the answer. They end when the pipes close.
                return Err(RunError::TimedOut {
                    command_line,
                    after: self.timeout,
                });
            }
            thread::sleep(Duration::from_millis(10));
        };

        // The command has exited. What it wrote is already in the pipes, so the readers finish at
        // once, unless a process it left behind holds them open: wait for them only for what is
        // left of the timeout, and at least [`GRACE`], then keep what was read.
        let until = Instant::now() + self.timeout.saturating_sub(started.elapsed()).max(GRACE);
        let stdout = stdout.collect(until);
        let mut stderr = stderr.collect(until);
        let code = exit_code(status);

        // The remote shell's report of the command's own status, which is not part of the output.
        let reported = if expect_report {
            exit_report(&stderr.tail)
        } else {
            None
        };
        if reported.is_some() {
            strip_exit_report(&mut stderr.kept);
        }

        // Only the report makes the status the command's. `ssh` ends with 255 when it failed
        // itself, as does a remote command that exits 255, and a status of any other number can
        // as well come from a forced command, a missing `sh`, an `ssh` that went to the
        // background, or a hop without `ssh`. Without the report the result is an error.
        if let Some(destination) = destination
            && expect_report
            && reported.is_none()
        {
            // A diagnostic, read as text.
            let stderr = String::from_utf8_lossy(&stderr.kept).into_owned();
            return Err(if code == 255 {
                RunError::Ssh {
                    destination,
                    stderr,
                }
            } else {
                RunError::Unreported {
                    destination,
                    status: code,
                    stderr,
                }
            });
        }
        // The command's own status, as the report has it, even if `ssh` then ended with another
        // (the connection dropped after the command had finished).
        Ok(Output {
            status: reported.unwrap_or(code),
            stdout: stdout.kept,
            stderr: stderr.kept,
            truncated: stdout.cut || stderr.cut,
            command_line,
        })
    }

    /// The arguments of the `ssh` command that runs `remote` on `destination`. `config` is the
    /// file named for this run, passed only where it is given: a path on this host means nothing
    /// on another one. `stdin_null_no` is whether to add `StdinNull=no`. `password` is whether
    /// the connection answers a password prompt, through the helper: `BatchMode` is then off,
    /// since it would keep `ssh` from asking, and `ssh` is held to the password methods and to
    /// one try.
    fn ssh_args(
        &self,
        destination: &str,
        remote: &[&str],
        config: Option<&Path>,
        stdin_null_no: bool,
        password: bool,
    ) -> Result<Vec<OsString>, RunError> {
        check_destination(destination)?;
        // `-T`: no terminal, whatever the config says (`RequestTTY force`). On a terminal the
        // remote side would echo what the runner sends on stdin back into the captured output.
        let mut args: Vec<OsString> = vec!["-T".into()];
        let mut options = vec![
            if password {
                "BatchMode=no"
            } else {
                "BatchMode=yes"
            }
            .to_string(),
            format!("ConnectTimeout={}", self.connect_timeout_secs),
            "ServerAliveInterval=15".to_string(),
            "ServerAliveCountMax=3".to_string(),
        ];
        if password {
            options.push("NumberOfPasswordPrompts=1".to_string());
            // One method, once a refusal has said which the host offers: both would let `ssh` try
            // the second with an empty answer after a wrong password, a second failure to count.
            options.push(format!(
                "PreferredAuthentications={}",
                self.credentials
                    .method(destination)
                    .unwrap_or("password,keyboard-interactive")
            ));
        }
        if stdin_null_no {
            // A host block with `StdinNull yes` would have `ssh` ignore the input.
            options.push("StdinNull=no".to_string());
        }
        for option in options {
            args.push("-o".into());
            args.push(option.into());
        }
        if let Some(config) = config {
            args.push("-F".into());
            args.push(config.as_os_str().to_owned());
        }
        // `--` first, so a destination can never be read as an option.
        args.push("--".into());
        args.push(destination.into());
        args.push(
            remote
                .iter()
                .map(|word| shell_quote(word))
                .collect::<Vec<_>>()
                .join(" ")
                .into(),
        );
        Ok(args)
    }

    /// Runs `argv` on the last of `hops`, reaching each hop over `ssh` from the one before it:
    /// the first from this host, the second from the first, and so on. Every hop is an `ssh`
    /// destination as in [`Target::Ssh`]. The connection options apply on every hop, `StdinNull=no` on the first only; the config file of this
    /// run applies only to the first, since the later hops are reached by the intermediate host's
    /// own `ssh` and its own configuration and keys. An empty `hops` runs `argv` on this host.
    ///
    /// `ssh` ends with 255 when it fails, and an outer `ssh` passes on the status of the command it
    /// ran: a failure of an inner hop therefore arrives as the outer `ssh` failing, and the message
    /// in its stderr names the host that failed.
    pub(crate) fn run_via(
        &self,
        hops: &[&str],
        argv: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Output, RunError> {
        let Some((first, later)) = hops.split_first() else {
            return self.run(&Target::Local, argv, stdin);
        };
        // The command reports its own status; the `ssh` to each later hop wraps it, the last hop
        // innermost, so the report comes out of the last hop and the one `ssh` that sees it.
        let mut command = wrap_remote(argv)?;
        for hop in later.iter().rev() {
            let refs: Vec<&str> = command.iter().map(String::as_str).collect();
            let mut inner = vec!["ssh".to_string()];
            // Nothing in these arguments came from a path: every word is text.
            // `StdinNull=no` is not added: the `ssh` that runs this is on another host, and its
            // version is not known.
            inner.extend(
                self.ssh_args(hop, &refs, None, false, false)?
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned()),
            );
            command = inner;
        }
        let refs: Vec<&str> = command.iter().map(String::as_str).collect();
        self.run_command(&Target::Ssh((*first).to_string()), &refs, stdin, true)
    }

    /// A runner from the command line: `--ssh-config`, `--ssh-timeout` and
    /// `--accept-new-host-keys`.
    pub(crate) fn from_options(
        ssh_config: Option<PathBuf>,
        ssh_timeout_secs: Option<u32>,
        accept_new_host_keys: bool,
    ) -> Self {
        let mut runner = Self::default().with_accept_new_host_keys(accept_new_host_keys);
        if let Some(secs) = ssh_timeout_secs {
            runner = runner.with_connect_timeout_secs(secs);
        }
        match ssh_config {
            Some(path) => runner.with_ssh_config(path),
            None => runner,
        }
    }

    /// Whether the local `ssh` has the `StdinNull` option (OpenSSH 8.7 and later), from `ssh -V`,
    /// asked once. An `ssh` that does not have it cannot be given it by a config file either, so
    /// nothing is overridden there; one whose version cannot be read by `deadline` is treated the
    /// same way.
    fn ssh_has_stdin_null(&self, deadline: Instant) -> bool {
        *self.stdin_null.get_or_init(|| {
            self.ssh_version(deadline)
                .iter()
                .any(|text| has_stdin_null(text))
        })
    }

    /// Whether the local `ssh` is OpenSSH 8.4 or later, which has `SSH_ASKPASS_REQUIRE`: an older
    /// one asks on the terminal even when told of a helper, and would wait there. One whose
    /// version cannot be read by `deadline` is treated as not having it.
    fn ssh_has_askpass_force(&self, deadline: Instant) -> bool {
        *self.askpass_force.get_or_init(|| {
            self.ssh_version(deadline)
                .iter()
                .any(|text| openssh_at_least(text, (8, 4)))
        })
    }

    /// What `ssh -G` resolves for `destination` from the config: one `name value` line each.
    /// `None` where that cannot be told.
    fn ssh_resolved(&self, destination: &str) -> Option<String> {
        check_destination(destination).ok()?;
        let mut args: Vec<OsString> = vec!["-G".into()];
        if let Some(config) = &self.ssh_config {
            args.push("-F".into());
            args.push(config.as_os_str().to_owned());
        }
        args.push("--".into());
        args.push(destination.into());
        let [_, resolved] = self.ssh_output(&args, Instant::now() + self.timeout);
        (!resolved.trim().is_empty()).then_some(resolved)
    }

    /// What `ssh -G` resolves for the command line `args` (a host with its options, as a
    /// `ProxyCommand` writes them), from the configuration `ssh` reads when run without `-F`, as
    /// the command's own `ssh` does. `None` where that cannot be told, a command with no host
    /// among them included.
    fn ssh_resolved_args(&self, args: &[String]) -> Option<String> {
        let mut all: Vec<OsString> = vec!["-G".into()];
        all.extend(args.iter().map(OsString::from));
        let [_, resolved] = self.ssh_output(&all, Instant::now() + self.timeout);
        (!resolved.trim().is_empty()).then_some(resolved)
    }

    /// The user `ssh` would log in as to `destination`: the one it names, else the one
    /// `ssh -G` resolves from the config. `None` where that cannot be told.
    fn ssh_user(&self, destination: &str) -> Option<String> {
        if let Some((user, _)) = destination.split_once('@') {
            return Some(user.to_string());
        }
        self.ssh_resolved(destination)?
            .lines()
            .find_map(|line| line.strip_prefix("user "))
            .map(|user| user.trim().to_string())
            .filter(|user| !user.is_empty())
    }

    /// The names the first hop goes by in a message of `ssh`: the host of the destination and the
    /// `HostName` the configuration gives it.
    fn first_hop_names(&self, destination: &str) -> Vec<String> {
        let mut names = vec![
            destination
                .rsplit_once('@')
                .map_or(destination, |(_, host)| host)
                .to_string(),
        ];
        // One `ssh -G` for both: it is a process of its own, and a hung one costs its timeout.
        if let Some(resolved) = self.ssh_resolved(destination) {
            // `ssh` names the host key alias, where there is one, in its messages and prompts.
            for key in ["hostname ", "hostkeyalias "] {
                names.extend(value_of(&resolved, key));
            }
        }
        names
    }

    /// Whether a hop of the `ProxyJump` of `destination` would show the same login `login`
    /// (`user@host`) in its password prompt as the destination. Each hop is resolved as `ssh`
    /// would (`ssh -G`: a `Host` alias, its user and its host key alias), since the prompt names
    /// what `ssh` resolved and no port, so the same host and user on another port cannot be told
    /// apart. A hop that cannot be resolved cannot be told apart either. A `ProxyCommand` is not
    /// read hop by hop: one that is `ssh` to the destination's host is refused.
    fn jump_shares_login(&self, destination: &str, login: &str) -> bool {
        // A `ProxyCommand` is read by what it is. One that is `ssh` is resolved below. One that is
        // a proxy program known to ask no password of its own (`tsh`, `nc`, ...) is passed,
        // unless it is told to start a program (an exec mode of `socat` or `ncat`). Any
        // other, a wrapper (`env ssh`, `sudo ssh`, `timeout 5 ssh`) or a program not known, is not
        // told apart and is refused, as is one written with shell syntax.
        if let Some(command) = self.ssh_resolved_value(destination, "proxycommand ")
            && !command.eq_ignore_ascii_case("none")
        {
            let host = login.split_once('@').map_or(login, |(_, host)| host);
            let program = command
                .split_whitespace()
                .next()
                .and_then(|word| word.rsplit('/').next())
                .unwrap_or("");
            // A command that a shell reads differently from the words split here (a variable, a
            // quote, a substitution, a glob) is not what is looked at: it is not read, and is
            // refused. Literal arguments are.
            if command.contains(|c: char| "$`'\"\\;|&<>(){}*?[]~".contains(c)) {
                return true;
            }
            if program != "ssh" && !NON_AUTHENTICATING_PROXIES.contains(&program) {
                return true;
            }
            // A known proxy told to start a program (`socat - EXEC:ssh`, `ncat -e ssh`) is not
            // only carrying bytes: what it starts is not read, and is refused.
            if proxy_starts_program(program, &command) {
                return true;
            }
            if program == "ssh" {
                // The login of the `ssh` the command runs, resolved by `ssh -G` over its own
                // arguments: refused when it is the destination's, and when it cannot be told (no
                // host in the command, or a token that is not expanded).
                let same_text = command
                    .to_ascii_lowercase()
                    .contains(&host.to_ascii_lowercase());
                let args = proxy_command_args(&command);
                if same_text || args.iter().any(|a| a.contains('%')) {
                    return true;
                }
                let proxied = self
                    .ssh_resolved_args(&args)
                    .as_deref()
                    .and_then(resolved_login);
                if proxied.is_none_or(|l| l.eq_ignore_ascii_case(login)) {
                    return true;
                }
            }
        }
        let Some(jump) = self.ssh_resolved_value(destination, "proxyjump ") else {
            return false;
        };
        jump.split(',').any(|hop| {
            let hop = hop.trim().trim_start_matches("ssh://");
            let (user, rest) = hop
                .rsplit_once('@')
                .map_or((None, hop), |(u, r)| (Some(u), r));
            let host = match rest.strip_prefix('[') {
                Some(v6) => v6.split(']').next().unwrap_or(""),
                None => rest.split(':').next().unwrap_or(""),
            };
            let target = user.map_or(host.to_string(), |u| format!("{u}@{host}"));
            self.target_shares_login(&target, login)
        })
    }

    /// Whether `ssh` to `target` (a host, an alias or `user@host`) would show `login` in its
    /// password prompt, as `ssh -G` resolves it: its user and its host key alias or host name. A
    /// target that cannot be resolved cannot be told apart, and counts as the same.
    fn target_shares_login(&self, target: &str, login: &str) -> bool {
        self.ssh_resolved(target)
            .as_deref()
            .and_then(resolved_login)
            .is_none_or(|l| l.eq_ignore_ascii_case(login))
    }

    /// Whether `ssh` reaches `destination` through another host: `ssh -G` shows a `ProxyJump` or
    /// a `ProxyCommand`. One whose configuration cannot be read is taken to be jumped.
    fn is_jumped(&self, destination: &str) -> bool {
        let Some(resolved) = self.ssh_resolved(destination) else {
            return true;
        };
        ["proxyjump ", "proxycommand "].iter().any(|key| {
            resolved
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .is_some_and(|value| !value.trim().eq_ignore_ascii_case("none"))
        })
    }

    /// The login `ssh` makes to `destination`, as `user@host`, from the user and the host name it
    /// resolves. `None` where that cannot be told.
    fn ssh_login(&self, destination: &str) -> Option<String> {
        // The prompt names the host key alias in place of the host name where there is one.
        let host = self
            .ssh_resolved_value(destination, "hostkeyalias ")
            .or_else(|| self.ssh_resolved_value(destination, "hostname "))?;
        let user = self.ssh_user(destination)?;
        Some(format!("{user}@{host}"))
    }

    /// One value of `ssh -G` for `destination`, by its key with the trailing space.
    fn ssh_resolved_value(&self, destination: &str, key: &str) -> Option<String> {
        value_of(&self.ssh_resolved(destination)?, key)
    }

    /// Asks the person to trust the key of `destination`, which `ssh` does not know, and on a yes
    /// adds exactly the key that was shown to their `known_hosts`. `Err` is what to tell them
    /// when it is not trusted, and why.
    fn trust_host_key(&self, destination: &str) -> Result<(), String> {
        if self.credentials.key_declined(destination) {
            return Err(format!(
                "nico-pre: the host key of {destination} was not trusted"
            ));
        }
        let (lines, shown) = self.learn_host_key(destination)?;
        let shown = shown.join(", ");
        let question = format!(
            "The host key of {destination} is not known ({shown}).\nTrust it and add it to \
             known_hosts? [y/N, a = yes for every host left in this run] "
        );
        match self
            .credentials
            .decide_key(destination, &question, self.accept_new_host_keys)
        {
            sshauth::KeyDecision::Trusted => {}
            sshauth::KeyDecision::Declined => {
                return Err(format!(
                    "nico-pre: the host key of {destination} was not trusted"
                ));
            }
            sshauth::KeyDecision::Nobody => {
                return Err(format!(
                    "nico-pre: the host key of {destination} is not in known_hosts ({shown}): \
                     connect once with ssh to trust it, run on a terminal, or pass \
                     --accept-new-host-keys"
                ));
            }
        }
        let files = self
            .ssh_resolved(destination)
            .ok_or_else(|| {
                format!("nico-pre: cannot tell which known_hosts file ssh uses for {destination}")
            })
            .and_then(|config| {
                let home = std::env::var_os("HOME").map(PathBuf::from);
                sshauth::known_hosts_files(&config, home.as_deref()).map_err(|why| {
                    format!(
                        "nico-pre: cannot use the known_hosts file ssh uses for {destination}: {why}"
                    )
                })
            })?;
        // The key is added to the first file; a key in any of them counts as recorded.
        let file = files[0].clone();
        // The person was asked while the file could change: a key recorded in the meantime for
        // the host is kept, never added to. The look and the write are one step to another
        // `nico-pre` that was asked about the same host: it waits and then looks again.
        let _lock = sshauth::lock_known_hosts(&file).map_err(|e| {
            format!(
                "nico-pre: cannot lock {} to add the key of {destination}: {e}",
                file.display()
            )
        })?;
        if self.key_already_recorded(destination, &files, &lines)? {
            eprintln!(
                "nico-pre: the host key of {destination} ({shown}) was recorded in {} while you \
                 were asked; nothing to add",
                file.display()
            );
            return Ok(());
        }
        sshauth::append_known_hosts(&file, &lines)
            .map_err(|e| format!("nico-pre: cannot add the key to {}: {e}", file.display()))?;
        eprintln!(
            "nico-pre: trusted the host key of {destination} ({shown}), added to {}",
            file.display()
        );
        Ok(())
    }

    /// Whether `files` (the known_hosts files `ssh` reads) already have the keys in `lines` for
    /// `destination`: `Ok(true)` when they have them all, `Ok(false)` when they have no key for
    /// the host, and an error when they have a different one, which is not to be written beside,
    /// or when the host's identity or a file cannot be looked up.
    fn key_already_recorded(
        &self,
        destination: &str,
        files: &[PathBuf],
        lines: &str,
    ) -> Result<bool, String> {
        // Nothing to compare with before the first host is recorded.
        let files: Vec<&PathBuf> = files.iter().filter(|f| f.exists()).collect();
        if files.is_empty() {
            return Ok(false);
        }
        let alias = self.ssh_resolved_value(destination, "hostkeyalias ");
        // Without the host's identity nothing can be said about what is recorded for it, and
        // nothing is added.
        let Some(host) = alias
            .clone()
            .or_else(|| self.ssh_resolved_value(destination, "hostname "))
        else {
            return Err(format!(
                "nico-pre: could not tell the host name ssh uses for {destination}, so whether \
                 known_hosts already has a key for it is not known; nothing was added"
            ));
        };
        let port = self
            .ssh_resolved_value(destination, "port ")
            .filter(|p| p != "22");
        // known_hosts has the host key alias as it is, or as `[host]:port`: both are looked up
        // for an alias, so a port that `ssh` adds or leaves out is found either way.
        let mut specs = Vec::new();
        match (&port, &alias) {
            (Some(port), None) => specs.push(format!("[{host}]:{port}")),
            (Some(port), Some(_)) => {
                specs.push(host.clone());
                specs.push(format!("[{host}]:{port}"));
            }
            (None, _) => specs.push(host),
        }
        let mut found = String::new();
        for file in &files {
            for spec in &specs {
                match self.keygen_run(&[
                    OsString::from("-F"),
                    OsString::from(spec),
                    OsString::from("-f"),
                    file.as_os_str().to_owned(),
                ]) {
                    Keygen::Output(text) => found.push_str(&text),
                    // `ssh-keygen -F` exits 1 when the host has no entry: nothing recorded.
                    Keygen::NoMatch => {}
                    Keygen::Failed => {
                        return Err(format!(
                            "nico-pre: could not check whether {} already has a key for \
                             {destination} (`ssh-keygen -F` failed or did not finish); nothing was \
                             added",
                            file.display()
                        ));
                    }
                }
            }
        }
        let recorded = sshauth::keys_in(&found);
        if recorded.is_empty() {
            return Ok(false);
        }
        let learned = sshauth::keys_in(lines);
        if learned.iter().all(|key| recorded.contains(key)) {
            return Ok(true);
        }
        let names: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
        Err(format!(
            "nico-pre: {} records a different key for {destination} than the one you were shown; \
             it was added while you were asked. Look into why before trusting either",
            names.join(" and ")
        ))
    }

    /// What `ssh-keygen` prints on stdout for `args`, when it succeeds within the deadline.
    fn keygen_output(&self, args: &[OsString]) -> Option<String> {
        match self.keygen_run(args) {
            Keygen::Output(text) => Some(text),
            Keygen::NoMatch | Keygen::Failed => None,
        }
    }

    /// Runs `ssh-keygen` with `args`, within [`Runner::keygen_deadline`]; a program that is still
    /// running then is stopped, and nothing is changed.
    fn keygen_run(&self, args: &[OsString]) -> Keygen {
        let mut command = Command::new(&self.keygen_program);
        // The passwords the operator set for hosts are for this tool, not for what it starts.
        self.set_env(&mut command);
        let Ok(mut child) = command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return Keygen::Failed;
        };
        let stdout = read_capped(child.stdout.take(), OUTPUT_CAP);
        let deadline = Instant::now() + self.keygen_deadline;
        let status = loop {
            match child.try_wait() {
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Ok(Some(status)) => break status,
                _ => {
                    child.kill().ok();
                    child.wait().ok();
                    return Keygen::Failed;
                }
            }
        };
        let until = Instant::now() + Duration::from_millis(200);
        let text = String::from_utf8_lossy(&stdout.collect(until).kept).into_owned();
        match status.code() {
            Some(0) => Keygen::Output(text),
            Some(1) => Keygen::NoMatch,
            _ => Keygen::Failed,
        }
    }

    /// The key the host presents, as known_hosts lines and fingerprints, read by a connection that
    /// authenticates nothing and runs nothing: `ssh` verifies the host key before it
    /// authenticates, with checking off and a private file to put it in, and is then left with no
    /// method to try. The same config applies, so a jump host and a host alias work as for the
    /// real connection.
    fn learn_host_key(&self, destination: &str) -> Result<(String, Vec<String>), String> {
        check_destination(destination).map_err(|e| e.to_string())?;
        let dir = sshauth::PrivateDir::new()
            .map_err(|e| format!("nico-pre: cannot make a private directory: {e}"))?;
        let file = dir.path().join("known_hosts");
        let mut args: Vec<OsString> = vec!["-T".into(), "-N".into()];
        for option in [
            "BatchMode=yes".to_string(),
            format!("ConnectTimeout={}", self.connect_timeout_secs),
            "StrictHostKeyChecking=no".to_string(),
            format!("UserKnownHostsFile=\"{}\"", file.display()),
            "GlobalKnownHostsFile=/dev/null".to_string(),
            "PreferredAuthentications=nico-pre-learn-host-key".to_string(),
        ] {
            args.push("-o".into());
            args.push(option.into());
        }
        if let Some(config) = &self.ssh_config {
            args.push("-F".into());
            args.push(config.as_os_str().to_owned());
        }
        args.push("--".into());
        args.push(destination.into());
        let [stderr, _] = self.ssh_output(&args, Instant::now() + self.timeout);
        let lines = std::fs::read_to_string(&file)
            .ok()
            .filter(|lines| {
                lines
                    .lines()
                    .any(|l| !l.trim().is_empty() && !l.starts_with('#'))
            })
            .ok_or_else(|| {
                format!(
                    "nico-pre: could not read the host key of {destination}: {}",
                    stderr.trim()
                )
            })?;
        let printed = self
            .keygen_output(&[
                OsString::from("-l"),
                OsString::from("-f"),
                file.as_os_str().to_owned(),
            ])
            .unwrap_or_default();
        let shown = sshauth::fingerprints(&printed);
        if shown.is_empty() {
            return Err(format!(
                "nico-pre: cannot show the fingerprint of the host key of {destination} \
                 (`ssh-keygen -l` gave none), so it is not offered for trust"
            ));
        }
        Ok((lines, shown))
    }

    /// What `ssh -V` prints.
    fn ssh_version(&self, deadline: Instant) -> [String; 2] {
        self.ssh_output(&[OsString::from("-V")], deadline)
    }

    /// What `ssh` prints, as `[stderr, stdout]`, for the arguments `args`, in an environment
    /// without the variables the runner withholds from `ssh`. The program is stopped at
    /// `deadline`; whatever it printed by then is the answer.
    fn ssh_output(&self, args: &[OsString], deadline: Instant) -> [String; 2] {
        let mut command = Command::new(&self.ssh_program);
        self.set_env(&mut command);
        let Ok(mut child) = command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return [String::new(), String::new()];
        };
        let stdout = read_capped(child.stdout.take(), OUTPUT_CAP);
        let stderr = read_capped(child.stderr.take(), OUTPUT_CAP);
        loop {
            match child.try_wait() {
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Ok(Some(_)) => break,
                _ => {
                    child.kill().ok();
                    child.wait().ok();
                    break;
                }
            }
        }
        // A process left behind may hold the pipes: do not wait on it.
        let until = Instant::now() + Duration::from_millis(200);
        // Each stream on its own: a diagnostic on one must not hide the banner on the other.
        [stderr, stdout]
            .map(|reader| String::from_utf8_lossy(&reader.collect(until).kept).into_owned())
    }

    /// The environment of a child the runner starts: what it is given, and without the variables
    /// it withholds.
    fn set_env(&self, command: &mut Command) {
        for (name, value) in &self.extra_env {
            command.env(name, value);
        }
        for name in &self.env_remove {
            command.env_remove(name);
        }
        // The passwords the operator set for hosts are for this tool, not for what it starts.
        for name in sshauth::withheld(std::env::vars_os().map(|(name, _)| name)) {
            command.env_remove(name);
        }
    }

    /// The program, its arguments and, for `ssh`, the destination.
    fn command_for(
        &self,
        target: &Target,
        argv: &[&str],
        with_stdin: bool,
        deadline: Instant,
        password: bool,
    ) -> Result<(OsString, Vec<OsString>, Option<String>), RunError> {
        let Some((first, rest)) = argv.split_first() else {
            return Err(RunError::Invalid("no command to run".to_string()));
        };
        match target {
            Target::Local => Ok((
                OsString::from(first),
                rest.iter().map(OsString::from).collect(),
                None,
            )),
            Target::Ssh(destination) => {
                let stdin_null_no = with_stdin && self.ssh_has_stdin_null(deadline);
                let args = self.ssh_args(
                    destination,
                    argv,
                    self.ssh_config.as_deref(),
                    stdin_null_no,
                    password,
                )?;
                Ok((self.ssh_program.clone(), args, Some(destination.clone())))
            }
        }
    }
}

/// An `ssh` destination is a host alias or `user@host`: no leading `-` (an option), no
/// whitespace or control characters.
fn check_destination(destination: &str) -> Result<(), RunError> {
    let bad = destination.is_empty()
        || destination.starts_with('-')
        || destination
            .chars()
            .any(|c| c.is_whitespace() || c.is_control());
    if bad {
        return Err(RunError::Invalid(format!(
            "`{destination}` is not an ssh destination (a Host alias or user@host)"
        )));
    }
    Ok(())
}

/// `arg` as one POSIX shell word: bare when it holds only characters the shell leaves alone,
/// else single-quoted with each `'` closed, escaped and reopened.
fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./=:@%+,".contains(c));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// What the remote shell runs: the command given as the arguments of this script, so its first
/// word is run as a program whatever it is, in a subshell so that `exec` cannot skip what follows,
/// then the command's status on the last line of stderr.
const REMOTE_SCRIPT: &str =
    r#"( "$@" ); s=$?; printf "\n@nico-pre-exit=%s@\n" "$s" >&2; exit "$s""#;
const EXIT_REPORT_START: &[u8] = b"\n@nico-pre-exit=";
const EXIT_REPORT_END: &[u8] = b"@\n";

/// `argv` as the words of the command a remote shell is given: `sh -c <script> sh <argv>`.
fn wrap_remote(argv: &[&str]) -> Result<Vec<String>, RunError> {
    if argv.is_empty() {
        return Err(RunError::Invalid("no command to run".to_string()));
    }
    let mut words = vec![
        "sh".to_string(),
        "-c".to_string(),
        REMOTE_SCRIPT.to_string(),
        "sh".to_string(),
    ];
    words.extend(argv.iter().map(|word| (*word).to_string()));
    Ok(words)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

/// Whether the output of `ssh -V` has a line that names OpenSSH 8.7 or later, the first with
/// `StdinNull`: `OpenSSH_9.6p1, OpenSSL 3.0.13`.
fn has_stdin_null(version: &str) -> bool {
    openssh_at_least(version, (8, 7))
}

/// Whether the output of `ssh -V` has a line that names OpenSSH `(major, minor)` or later.
fn openssh_at_least(version: &str, least: (u32, u32)) -> bool {
    version.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix("OpenSSH_") else {
            return false;
        };
        let mut numbers = rest
            .split(|c: char| !c.is_ascii_digit())
            .map(|n| n.parse::<u32>());
        match (numbers.next(), numbers.next()) {
            (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= least,
            _ => false,
        }
    })
}

/// The status the remote shell reported at the end of `tail`, when it did.
fn exit_report(tail: &[u8]) -> Option<i32> {
    let body = tail.strip_suffix(EXIT_REPORT_END)?;
    let start = rfind(body, EXIT_REPORT_START)?;
    std::str::from_utf8(&body[start + EXIT_REPORT_START.len()..])
        .ok()?
        .parse()
        .ok()
}

/// Drops the report from the end of `kept`. When stderr was cut at the size limit the report is
/// not in `kept`, only in the tail, and there is nothing to drop.
fn strip_exit_report(kept: &mut Vec<u8>) {
    let from = kept.len().saturating_sub(TAIL);
    if let Some(at) = rfind(&kept[from..], EXIT_REPORT_START) {
        kept.truncate(from + at);
    }
}

fn display_command(program: &OsString, args: &[OsString]) -> String {
    std::iter::once(program)
        .chain(args)
        .map(|a| shell_quote(&a.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        128 + status.signal().unwrap_or(0)
    }
    #[cfg(not(unix))]
    {
        -1
    }
}

/// The least time the readers get after the command exits, however little of the timeout is left.
const GRACE: Duration = Duration::from_millis(250);

/// How much of the end of a stream is kept even when the rest is cut at the size limit.
const TAIL: usize = 64;

/// What was read from a stream.
#[derive(Default)]
struct Capture {
    /// The first bytes, up to the size limit.
    kept: Vec<u8>,
    /// Whether bytes past the limit were dropped.
    cut: bool,
    /// The last bytes of the stream, whether or not they fit in `kept`.
    tail: Vec<u8>,
}

/// A stream being read on its own thread, up to a cap.
struct Reader {
    state: Arc<Mutex<Capture>>,
    done: Receiver<()>,
}

impl Reader {
    /// What was read, once the stream ends or `until` passes, whichever is first; `cut` is also
    /// set when it was `until`.
    fn collect(self, until: Instant) -> Capture {
        let ended = self
            .done
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .is_ok();
        let mut capture =
            std::mem::take(&mut *self.state.lock().unwrap_or_else(|e| e.into_inner()));
        // Not at the end of the stream: bytes written later are not in this capture.
        capture.cut |= !ended;
        capture
    }
}

/// Reads `stream` on a thread, keeping at most `cap` bytes and dropping the rest, so a command
/// that writes without end cannot stall or fill memory.
fn read_capped<R: Read + Send + 'static>(stream: Option<R>, cap: usize) -> Reader {
    let state = Arc::new(Mutex::new(Capture::default()));
    let (finished, done) = mpsc::channel();
    let shared = Arc::clone(&state);
    thread::spawn(move || {
        if let Some(mut stream) = stream {
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut capture = shared.lock().unwrap_or_else(|e| e.into_inner());
                        let room = cap.saturating_sub(capture.kept.len());
                        if n > room {
                            capture.kept.extend_from_slice(&chunk[..room]);
                            capture.cut = true;
                        } else {
                            capture.kept.extend_from_slice(&chunk[..n]);
                        }
                        capture.tail.extend_from_slice(&chunk[..n]);
                        let excess = capture.tail.len().saturating_sub(TAIL);
                        capture.tail.drain(..excess);
                    }
                }
            }
        }
        finished.send(()).ok();
    });
    Reader { state, done }
}

/// Writes an executable `/bin/sh` script running `body`, and returns once it can be started.
///
/// Tests run in parallel. A thread that forks while this one still has the script open for
/// writing hands the child a copy of that descriptor, and until the child's `exec` closes it,
/// starting the script fails with "text file busy" (ETXTBSY). So the script is started once, here,
/// until that no longer happens; after that it cannot happen again, as nothing opens it for
/// writing.
#[cfg(all(test, unix))]
pub(crate) fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    const PROBE: &str = "NICO_PRE_TEST_SCRIPT_PROBE";
    std::fs::write(
        path,
        format!("#!/bin/sh\n[ -n \"${PROBE}\" ] && exit 0\n{body}\n"),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..1000 {
        match Command::new(path).env(PROBE, "1").status() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("cannot start {}: {e}", path.display()),
            Ok(_) => return,
        }
    }
    panic!("{} stayed busy", path.display());
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    use super::*;

    fn run_local(argv: &[&str]) -> Result<Output, RunError> {
        Runner::default().run(&Target::Local, argv, None)
    }

    /// A test that panics inside `with_test_runner` does not leave its runner for the next one.
    #[test]
    fn a_panic_clears_the_test_runner() {
        let result = std::panic::catch_unwind(|| {
            with_test_runner(Runner::default(), || panic!("a failing test"))
        });
        assert!(result.is_err());
        assert!(TEST_RUNNER.with(|slot| slot.borrow().is_none()));
    }

    /// A stand-in `ssh`: a script in `dir` that runs `body`.
    fn fake_ssh(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("ssh");
        write_script(&path, body);
        path
    }

    /// The shell snippet that writes the report the remote shell writes when a command ends.
    fn report(status: i32) -> String {
        format!(r#"printf '\n@nico-pre-exit={status}@\n' >&2"#)
    }

    /// `body`, then the report of `status`: a stand-in `ssh` whose remote command ended so.
    fn with_report(body: &str, status: i32) -> String {
        format!("{body}; {}", report(status))
    }

    /// `body`, behind an answer to `ssh -V`: a stand-in `ssh` of that version.
    fn with_version(version: &str, body: &str) -> String {
        format!(r#"[ "$1" = -V ] && {{ echo '{version}' >&2; exit 0; }}; {body}"#)
    }

    /// A stand-in `ssh` body that prints its arguments, one a line, then reports success.
    fn arg_lister() -> String {
        with_report(r#"for a in "$@"; do printf '%s\n' "$a"; done"#, 0)
    }

    /// A stand-in `ssh` that is its own remote host: it runs the command string it is given with
    /// `sh -c`, as the login shell of a remote host would.
    fn local_remote(dir: &Path) -> PathBuf {
        fake_ssh(dir, r#"for last; do :; done; sh -c "$last""#)
    }

    /// The command string `ssh` is given for `words`: the script, with the words as arguments.
    fn remote_string(words: &str) -> String {
        format!("sh -c {} sh {words}", shell_quote(REMOTE_SCRIPT))
    }

    /// Output that is not text comes back byte for byte, not repaired into text.
    #[test]
    fn output_that_is_not_text_is_kept_as_it_is() {
        let out = run_local(&["printf", r"\377\376a\000b"]).unwrap();
        assert_eq!(out.stdout, [0xff, 0xfe, b'a', 0, b'b']);
        let err = run_local(&["sh", "-c", r"printf '\377' >&2"]).unwrap();
        assert_eq!(err.stderr, [0xff]);
    }

    /// A command that ran returns its streams and status, a failing one included.
    #[test]
    fn a_command_that_ran_returns_its_output_and_status() {
        let ok = run_local(&["printf", "%s", "hello"]).unwrap();
        assert_eq!((ok.status, ok.stdout_text().as_str()), (0, "hello"));
        let failed = run_local(&["sh", "-c", "echo oops >&2; exit 3"]).unwrap();
        assert_eq!((failed.status, failed.stderr_text().trim()), (3, "oops"));
        let signalled = run_local(&["sh", "-c", "kill -TERM $$"]).unwrap();
        assert_eq!(signalled.status, 128 + 15);
    }

    /// What cannot run is an error, not a status: no program, an empty command line, a hang.
    #[test]
    fn a_command_that_could_not_run_is_an_error() {
        assert!(matches!(
            run_local(&["nico-pre-no-such-program"]),
            Err(RunError::NotFound { .. })
        ));
        assert!(matches!(run_local(&[]), Err(RunError::Invalid(_))));
        let quick = Runner::default().with_timeout(Duration::from_millis(150));
        let started = Instant::now();
        let hung = quick.run(&Target::Local, &["sleep", "5"], None);
        assert!(matches!(hung, Err(RunError::TimedOut { .. })), "{hung:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// Input reaches the command on stdin, and the command line that is recorded does not hold it.
    #[test]
    fn stdin_reaches_the_command_and_stays_out_of_the_recorded_line() {
        let out = Runner::default()
            .run(&Target::Local, &["cat"], Some(b"s3cret-value"))
            .unwrap();
        assert_eq!(out.stdout_text(), "s3cret-value");
        assert!(!out.command_line.contains("s3cret"), "{}", out.command_line);
    }

    /// Output past the limit is dropped and said to be, and a noisy command cannot stall.
    #[test]
    fn output_past_the_limit_is_cut_and_flagged() {
        let small = Runner::default().with_max_output(16);
        let out = small
            .run(
                &Target::Local,
                &["sh", "-c", "yes x | head -c 200000"],
                None,
            )
            .unwrap();
        assert_eq!(out.stdout.len(), 16);
        assert!(out.truncated);
    }

    /// The `ssh` command line: the options that keep it from waiting on a person, the optional
    /// config, `--` before the destination, and the remote command quoted as one string.
    #[test]
    fn the_ssh_command_line_is_built_for_a_run_nobody_attends() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &arg_lister());
        let runner = Runner::default().with_ssh_program(&ssh);
        let target = Target::Ssh("dpu1".to_string());
        let out = runner.run(&target, &["echo", "a b", "it's"], None).unwrap();
        let text = out.stdout_text();
        let args: Vec<&str> = text.lines().collect();
        assert_eq!(
            args,
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                "dpu1",
                remote_string(r"echo 'a b' 'it'\''s'").as_str(),
            ]
        );
        assert!(!args.contains(&"StdinNull=no"), "no input, no override");

        // With input to send, an `ssh` that has the option is told to read it, and no
        // `IgnoreUnknown` is passed: it would hide the one in the user's own config.
        let ssh = fake_ssh(
            dir.path(),
            &with_version("OpenSSH_9.6p1, OpenSSL 3.0.13", &arg_lister()),
        );
        let runner = Runner::default().with_ssh_program(&ssh);
        let with_input = runner.run(&target, &["cat"], Some(b"x")).unwrap();
        let text = with_input.stdout_text();
        let args: Vec<&str> = text.lines().collect();
        assert!(args.contains(&"StdinNull=no"), "{args:?}");
        assert!(
            !args.iter().any(|a| a.contains("IgnoreUnknown")),
            "{args:?}"
        );

        let config = dir.path().join("my_ssh_config");
        let with_config = runner
            .with_ssh_config(config.clone())
            .with_connect_timeout_secs(3)
            .run(&target, &["true"], None)
            .unwrap();
        let text = with_config.stdout_text();
        let args: Vec<&str> = text.lines().collect();
        assert!(args.contains(&"ConnectTimeout=3"), "{args:?}");
        let f = args.iter().position(|a| *a == "-F").expect("-F passed");
        assert_eq!(args[f + 1], config.to_str().unwrap());
        assert!(f < args.iter().position(|a| *a == "--").unwrap());
    }

    /// `StdinNull=no` is sent only to an `ssh` that has the option: 8.7 and later by `ssh -V`.
    /// An older one, or one whose version cannot be read, gets no override, so nothing fails on
    /// an option it does not know.
    #[test]
    fn stdin_null_is_overridden_only_where_ssh_has_it() {
        let versions = [
            ("OpenSSH_8.6p1, OpenSSL 1.1.1", false),
            ("OpenSSH_8.7p1, OpenSSL 3.0.1", true),
            ("OpenSSH_8.9p1 Ubuntu-3ubuntu0.10, OpenSSL 3.0.2", true),
            ("OpenSSH_9.9p2, LibreSSL 3.3.6", true),
            ("OpenSSH_10.0p2, OpenSSL 3.5.0", true),
            ("OpenSSH_7.4p1, OpenSSL 1.0.2k-fips", false),
            ("OpenSSH_8", false),
            ("Dropbear v2022.83", false),
            ("", false),
        ];
        for (version, has) in versions {
            assert_eq!(has_stdin_null(version), has, "{version:?}");
            let dir = tempfile::tempdir().unwrap();
            let ssh = fake_ssh(dir.path(), &with_version(version, &arg_lister()));
            let out = Runner::default()
                .with_ssh_program(&ssh)
                .run(&Target::Ssh("h".to_string()), &["cat"], Some(b"x"))
                .unwrap();
            let text = out.stdout_text();
            let args: Vec<&str> = text.lines().collect();
            assert_eq!(args.contains(&"StdinNull=no"), has, "{version:?}: {args:?}");
        }
    }

    /// The `ssh -V` that precedes a run with input is run without the variable that holds the
    /// secret, as the `ssh` that follows is.
    #[test]
    fn the_version_probe_does_not_get_the_withheld_variable() {
        const SECRET: &str = "NICO_PRE_TEST_SECRET";
        // Answers with a version only where the variable is absent.
        let body = format!(
            r#"[ "$1" = -V ] && {{ [ -z "${{{SECRET}+x}}" ] && echo OpenSSH_9.6p1 >&2; exit 0; }}; {}"#,
            arg_lister()
        );
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &body);
        let target = Target::Ssh("h".to_string());
        let stdin_null = |runner: Runner| {
            let out = runner
                .with_ssh_program(&ssh)
                .with_env(SECRET, "s3cret")
                .run(&target, &["cat"], Some(b"x"))
                .unwrap();
            out.stdout_text().lines().any(|a| a == "StdinNull=no")
        };
        // Withheld: the probe does not see it and answers with a version.
        assert!(stdin_null(Runner::default().without_env(SECRET)));
        // Not withheld: the probe sees it and says nothing, so nothing is overridden.
        assert!(!stdin_null(Runner::default()));
    }

    /// An `ssh -V` that does not answer counts against the deadline of the run: the run ends at
    /// its timeout, as for a command that does not answer, and the `ssh` that would run the
    /// command is not started after it.
    #[test]
    fn a_version_probe_that_hangs_is_stopped_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        // The probe removes the program it is, so a later attempt to start it would fail with
        // "not found" instead of timing out.
        let body = format!(
            r#"[ "$1" = -V ] && {{ rm -f "$0"; sleep 10; exit 0; }}; {}"#,
            arg_lister()
        );
        let ssh = fake_ssh(dir.path(), &body);
        let started = Instant::now();
        let err = Runner::default()
            .with_ssh_program(&ssh)
            .with_timeout(Duration::from_secs(1))
            .run(&Target::Ssh("h".to_string()), &["cat"], Some(b"x"))
            .unwrap_err();
        assert!(matches!(err, RunError::TimedOut { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// A diagnostic on one stream of `ssh -V` does not hide the banner on the other.
    #[test]
    fn the_banner_is_found_on_either_stream() {
        for body in [
            r#"echo 'warning: something' >&2; echo OpenSSH_9.6p1, OpenSSL"#,
            r#"echo 'warning: something'; echo OpenSSH_9.6p1, OpenSSL >&2"#,
            r#"echo 'warning: something' >&2; echo OpenSSH_9.6p1, OpenSSL >&2"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let body = format!(
                r#"[ "$1" = -V ] && {{ {body}; exit 0; }}; {}"#,
                arg_lister()
            );
            let ssh = fake_ssh(dir.path(), &body);
            let out = Runner::default()
                .with_ssh_program(&ssh)
                .run(&Target::Ssh("h".to_string()), &["cat"], Some(b"x"))
                .unwrap();
            assert!(
                out.stdout_text().lines().any(|a| a == "StdinNull=no"),
                "{body}"
            );
        }
    }

    /// A destination is only refused for what `ssh` would misread, not for its length: a long
    /// `user@alias` that `ssh` resolves is reached.
    #[test]
    fn a_long_user_and_alias_is_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &with_report("true", 0));
        let destination = format!("{}@{}", "u".repeat(30), "h".repeat(225));
        assert_eq!(destination.len(), 256);
        let out = Runner::default()
            .with_ssh_program(&ssh)
            .run(&Target::Ssh(destination), &["true"], None)
            .unwrap();
        assert_eq!(out.status, 0);
    }

    /// The status of a command is the one it reported, also when `ssh` ends with another one,
    /// as when the connection drops after the command has finished.
    #[test]
    fn the_reported_status_wins_over_the_status_of_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &format!("echo out; {}; exit 255", report(0)));
        let out = Runner::default()
            .with_ssh_program(&ssh)
            .run(&Target::Ssh("h".to_string()), &["true"], None)
            .unwrap();
        assert_eq!(out.status, 0);
        assert_eq!(out.stdout_text(), "out\n");
        assert_eq!(out.stderr_text(), "");
    }

    /// A command run through two hops is quoted once for each: the shell of the first host sees
    /// the `ssh` to the second as one command, and that `ssh` hands the original command, quoted
    /// as it was given, to the second host's shell. The config file of this run stays on the first
    /// hop, and the connection options are on both.
    #[test]
    fn a_command_through_two_hops_survives_both_shells() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &arg_lister());
        let config = dir.path().join("cfg");
        let runner = Runner::default()
            .with_ssh_program(&ssh)
            .with_ssh_config(config);
        let out = runner
            .run_via(
                &["cp1", "root@dpu1"],
                &["vtysh", "-c", "show bgp summary"],
                None,
            )
            .unwrap();
        let outer_text = out.stdout_text();
        let outer: Vec<&str> = outer_text.lines().collect();
        let dest = outer.iter().position(|a| *a == "cp1").unwrap();
        assert!(outer.contains(&"-F"), "{outer:?}");
        let remote = outer[dest + 1];
        assert!(remote.starts_with("ssh -T -o BatchMode=yes"), "{remote}");
        assert!(!remote.contains("-F"), "{remote}");

        // Play the first host's shell: it runs the string, with a stand-in `ssh` on its PATH.
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap()
        );
        let inner = Command::new("sh")
            .arg("-c")
            .arg(remote)
            .env("PATH", path)
            .output()
            .unwrap();
        let inner: Vec<String> = String::from_utf8(inner.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let tail = &inner[inner.len() - 3..];
        assert_eq!(
            tail,
            [
                "--",
                "root@dpu1",
                remote_string("vtysh -c 'show bgp summary'").as_str()
            ]
        );
        assert!(inner.contains(&"BatchMode=yes".to_string()), "{inner:?}");

        // No hops: the command runs here.
        let local = runner
            .run_via(&[], &["printf", "%s", "here"], None)
            .unwrap();
        assert_eq!(local.stdout_text(), "here");
        // A hop that is not a host is refused before anything runs.
        let bad = runner.run_via(&["cp1", "-oProxyCommand=x"], &["true"], None);
        assert!(matches!(bad, Err(RunError::Invalid(_))));
    }

    /// The command-line options build a runner, and the configured one is what checks get.
    #[test]
    fn options_from_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &arg_lister());
        let runner = Runner::from_options(Some(PathBuf::from("/tmp/my_cfg")), Some(25), false)
            .with_ssh_program(&ssh);
        let out = runner
            .run(&Target::Ssh("h".to_string()), &["true"], None)
            .unwrap();
        let text = out.stdout_text();
        let args: Vec<&str> = text.lines().collect();
        assert!(args.contains(&"ConnectTimeout=25"), "{args:?}");
        assert!(args.contains(&"/tmp/my_cfg"), "{args:?}");
        assert!(Runner::from_options(None, None, true).accept_new_host_keys);
        assert!(!Runner::from_options(None, None, false).accept_new_host_keys);
        let plain = Runner::from_options(None, None, false).with_ssh_program(&ssh);
        let out = plain
            .run(&Target::Ssh("h".to_string()), &["true"], None)
            .unwrap();
        assert!(
            out.stdout_text().contains("ConnectTimeout=10"),
            "{}",
            out.stdout_text()
        );
        assert!(!out.stdout_text().contains("-F"), "{}", out.stdout_text());
    }

    /// A command that has timed out is given up on at the deadline, even when a process it
    /// started still holds its output pipes; one that exited normally is not waited for past the
    /// time left, with what it wrote already read.
    #[test]
    fn a_process_left_holding_the_pipes_does_not_hold_the_runner() {
        let dir = tempfile::tempdir().unwrap();
        let target = Target::Ssh("h".to_string());

        // Killed at the timeout; the `sleep` it started keeps the pipes.
        let hung = fake_ssh(dir.path(), "sleep 4");
        let runner = Runner::default()
            .with_ssh_program(&hung)
            .with_timeout(Duration::from_secs(1));
        let started = Instant::now();
        let err = runner.run(&target, &["true"], None).unwrap_err();
        assert!(matches!(err, RunError::TimedOut { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );

        // Exited at once, leaving a `sleep` that keeps the pipes: what it wrote comes back.
        let left = fake_ssh(
            dir.path(),
            &format!("{}; sleep 4 &", with_report("echo hi", 0)),
        );
        let runner = Runner::default()
            .with_ssh_program(&left)
            .with_timeout(Duration::from_secs(1));
        let started = Instant::now();
        let out = runner.run(&target, &["true"], None).unwrap();
        assert_eq!(out.stdout_text(), "hi\n");
        assert!(out.truncated, "the output may be incomplete, and says so");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    /// An exit status of 255 is `ssh` failing; any other status is the remote command's.
    #[test]
    fn ssh_failing_is_told_apart_from_the_remote_command_failing() {
        let dir = tempfile::tempdir().unwrap();
        let target = Target::Ssh("user@10.0.0.9".to_string());

        let remote = fake_ssh(
            dir.path(),
            &format!("{}; exit 7", with_report("echo bad >&2", 7)),
        );
        let out = Runner::default()
            .with_ssh_program(&remote)
            .run(&target, &["false"], None)
            .unwrap();
        assert_eq!(out.status, 7);

        let ssh = fake_ssh(
            dir.path(),
            "echo 'user@10.0.0.9: Permission denied (publickey).' >&2; exit 255",
        );
        let err = Runner::default()
            .with_ssh_program(&ssh)
            .run(&target, &["true"], None)
            .unwrap_err();
        assert!(matches!(err, RunError::Ssh { .. }), "{err:?}");
        let shown = err.to_string();
        assert!(shown.contains("Permission denied"), "{shown}");
        assert!(shown.contains("tsh login"), "{shown}");

        let refused = fake_ssh(dir.path(), "echo 'Connection refused' >&2; exit 255");
        let shown = Runner::default()
            .with_ssh_program(&refused)
            .run(&target, &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(!shown.contains("tsh login"), "{shown}");
    }

    /// A status without the report is not the command's, whatever the number: an `ssh` that
    /// returns 0 early (`ForkAfterAuthentication`), a forced command, a shell that never reached
    /// the script. It is an error that carries `ssh`'s own message.
    #[test]
    fn a_status_without_the_report_is_not_taken_as_the_commands() {
        let dir = tempfile::tempdir().unwrap();
        let target = Target::Ssh("cp1".to_string());
        for (body, status) in [
            ("exit 0", 0),
            ("echo 'sh: ssh: not found' >&2; exit 127", 127),
        ] {
            let ssh = fake_ssh(dir.path(), body);
            let err = Runner::default()
                .with_ssh_program(&ssh)
                .run(&target, &["hostname"], None)
                .unwrap_err();
            let RunError::Unreported { status: got, .. } = &err else {
                panic!("{body}: {err:?}");
            };
            assert_eq!(*got, status);
            assert!(
                err.to_string().contains("without the remote shell"),
                "{err}"
            );
        }
        // The same status with the report is the command's.
        let ssh = fake_ssh(
            dir.path(),
            &format!("{}; exit 127", with_report("true", 127)),
        );
        let out = Runner::default()
            .with_ssh_program(&ssh)
            .run(&target, &["nope"], None)
            .unwrap();
        assert_eq!(out.status, 127);
        // Through a hop the report comes out of the last one: a first hop without it is an error.
        let ssh = fake_ssh(dir.path(), "echo 'ssh: command not found' >&2; exit 127");
        let err = Runner::default()
            .with_ssh_program(&ssh)
            .run_via(&["cp1", "dpu1"], &["hostname"], None)
            .unwrap_err();
        assert!(err.to_string().contains("command not found"), "{err}");
    }

    /// A destination that `ssh` would read as an option or as several words is refused before
    /// anything runs.
    #[test]
    fn a_destination_that_is_not_a_host_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &with_report("echo should-not-run", 0));
        let runner = Runner::default().with_ssh_program(&ssh);
        for bad in ["", "-oProxyCommand=touch /tmp/x", "a b", "host\nname", "-F"] {
            let result = runner.run(&Target::Ssh(bad.to_string()), &["true"], None);
            assert!(matches!(result, Err(RunError::Invalid(_))), "{bad:?}");
        }
        for good in ["dpu1", "root@10.10.248.88", "dc1-sc2.example.net"] {
            assert!(
                runner
                    .run(&Target::Ssh(good.to_string()), &["true"], None)
                    .is_ok()
            );
        }
    }

    /// A remote command that itself exits 255 is a result, with its output and the stderr it
    /// wrote exactly (the report is not part of it); `ssh` failing with 255 is still an error.
    #[test]
    fn a_remote_command_exiting_255_is_told_apart_from_ssh_failing() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Runner::default().with_ssh_program(local_remote(dir.path()));
        let target = Target::Ssh("h".to_string());

        let out = runner
            .run(
                &target,
                &["sh", "-c", "printf result; printf err >&2; exit 255"],
                None,
            )
            .unwrap();
        assert_eq!(out.status, 255);
        assert_eq!(out.stdout_text(), "result");
        assert_eq!(out.stderr_text(), "err", "stderr has no trailing newline");

        let out = runner
            .run(&target, &["sh", "-c", "printf 'e\n' >&2; exit 4"], None)
            .unwrap();
        assert_eq!((out.status, out.stderr_text().as_str()), (4, "e\n"));

        let failing = fake_ssh(dir.path(), "echo 'Connection refused' >&2; exit 255");
        let err = Runner::default()
            .with_ssh_program(&failing)
            .run(&target, &["true"], None)
            .unwrap_err();
        assert!(matches!(err, RunError::Ssh { .. }), "{err:?}");
    }

    /// The report is found even when stderr is cut at the size limit.
    #[test]
    fn the_report_survives_output_cut_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Runner::default()
            .with_ssh_program(local_remote(dir.path()))
            .with_max_output(16);
        let out = runner
            .run(
                &Target::Ssh("h".to_string()),
                &["sh", "-c", "yes x | head -c 100000 >&2; exit 255"],
                None,
            )
            .unwrap();
        assert_eq!(out.status, 255);
        assert!(out.truncated);
        assert_eq!(out.stderr.len(), 16);
        assert!(!out.stderr_text().contains("nico-pre-exit"));
    }

    /// The command word runs as a program, never as shell syntax: `!` is not negation here. The
    /// arguments reach the command as they were given, spaces, quotes and `$` included, and
    /// input reaches it too.
    #[test]
    fn the_command_runs_as_given_on_a_real_shell() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Runner::default().with_ssh_program(local_remote(dir.path()));
        let target = Target::Ssh("h".to_string());

        let negated = runner.run(&target, &["!", "true"], None).unwrap();
        assert_eq!(negated.status, 127, "{}", negated.stderr_text());

        let out = runner
            .run(&target, &["printf", "%s|", "a b", "it's", "$HOME"], None)
            .unwrap();
        assert_eq!(out.stdout_text(), "a b|it's|$HOME|");

        let out = runner.run(&target, &["cat"], Some(b"payload")).unwrap();
        assert_eq!(out.stdout_text(), "payload");
    }

    /// `exec` as the command word replaces the remote shell's subshell, not the script: the
    /// status is still reported, so a command that exits 255 is told from `ssh` failing.
    #[test]
    fn exec_does_not_skip_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Runner::default().with_ssh_program(local_remote(dir.path()));
        let out = runner
            .run(
                &Target::Ssh("h".to_string()),
                &["exec", "sh", "-c", "exit 255"],
                None,
            )
            .unwrap();
        assert_eq!(out.status, 255);
    }

    /// A timeout too long to add to the clock is cut to a day, not a panic; a variable the
    /// runner is told to drop is not in the child's environment, and others are.
    #[test]
    fn a_huge_timeout_and_a_removed_variable() {
        let forever = Runner::default().with_timeout(Duration::MAX);
        assert_eq!(forever.timeout, MAX_TIMEOUT);
        assert_eq!(
            forever
                .run(&Target::Local, &["printf", "ok"], None)
                .unwrap()
                .stdout_text(),
            "ok"
        );

        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(
            dir.path(),
            &with_report(r#"printf '%s' "${HOME-unset}""#, 0),
        );
        let kept = Runner::default().with_ssh_program(&ssh);
        let shown = |runner: &Runner| {
            runner
                .run(&Target::Ssh("h".to_string()), &["true"], None)
                .unwrap()
                .stdout_text()
        };
        if shown(&kept) == "unset" {
            return; // This environment has no HOME to drop.
        }
        assert_eq!(shown(&kept.without_env("HOME")), "unset");
    }

    /// A config path that is not valid UTF-8 reaches `ssh` as it is.
    #[test]
    fn a_config_path_is_not_changed_on_the_way_to_ssh() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), &arg_lister());
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/cfg-\xff"));
        let out = Runner::default()
            .with_ssh_program(&ssh)
            .with_ssh_config(path)
            .run(&Target::Ssh("h".to_string()), &["true"], None)
            .unwrap();
        assert!(
            out.stdout
                .windows(10)
                .any(|window| window == b"/tmp/cfg-\xff"),
            "{:?}",
            out.stdout_text()
        );
    }

    /// What one call of the stand-in `ssh` of [`password_host`] saw: its arguments, and the two
    /// variables a password connection is given.
    struct Call {
        args: String,
        require: String,
        value: String,
    }

    /// A stand-in `ssh` for a host that wants a password. It answers `-V` with `version` and `-G`
    /// with the user `nicouser`; a connection given the password `accepted` through the helper's
    /// variable succeeds, any other fails with `refusal`. Each connection is logged in `log`.
    fn password_host(
        dir: &Path,
        version: &str,
        accepted: &str,
        refusal: &str,
    ) -> (PathBuf, PathBuf) {
        let log = dir.join("calls");
        let body = r#"
[ "$1" = -V ] && { echo 'VERSION' >&2; exit 0; }
[ "$1" = -G ] && { echo 'user nicouser'; exit 0; }
printf '%s|%s|%s\n' "$*" "${SSH_ASKPASS_REQUIRE:-}" "$(cat "${NICO_PRE_ASKPASS_FILE:-/dev/null}" 2>/dev/null)" >> 'LOG'
if [ "$(cat "${NICO_PRE_ASKPASS_FILE:-/dev/null}" 2>/dev/null)" = 'ACCEPTED' ]; then echo hello; REPORT; else echo 'REFUSAL' >&2; exit 255; fi"#
            .replace("VERSION", version)
            .replace("LOG", &log.to_string_lossy())
            .replace("ACCEPTED", accepted)
            .replace("REFUSAL", refusal)
            .replace("REPORT", &report(0));
        (fake_ssh(dir, &body), log)
    }

    const WANTS_PASSWORD: &str = "h: Permission denied (publickey,password).";

    /// The connections the stand-in `ssh` took, in order.
    fn calls(log: &Path) -> Vec<Call> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let mut parts = line.splitn(3, '|');
                Call {
                    args: parts.next().unwrap().to_string(),
                    require: parts.next().unwrap().to_string(),
                    value: parts.next().unwrap().to_string(),
                }
            })
            .collect()
    }

    fn password_runner(ssh: &Path, source: &Arc<crate::sshauth::Scripted>) -> Runner {
        Runner::default()
            .with_ssh_program(ssh)
            .with_password_source(source.clone())
    }

    /// A host that wants a password is connected to silently first, then once with the password,
    /// which is asked for once, handed over the helper and not in the arguments, and remembered:
    /// the next command goes straight to the password connection.
    #[test]
    fn a_host_that_wants_a_password_is_asked_once_and_remembered() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let (ssh, log) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", WANTS_PASSWORD);
        let source = Scripted::new(&[], &["hunter2"]);
        let runner = password_runner(&ssh, &source);
        let target = Target::Ssh("control22".to_string());

        let out = runner.run(&target, &["true"], None).unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        assert!(
            !out.command_line.contains("hunter2"),
            "{}",
            out.command_line
        );
        let seen = calls(&log);
        assert_eq!(
            seen.len(),
            2,
            "one silent connection, one with the password"
        );
        assert!(seen[0].args.contains("BatchMode=yes"), "{}", seen[0].args);
        assert!(seen[0].value.is_empty() && seen[0].require.is_empty());
        for option in [
            "BatchMode=no",
            "NumberOfPasswordPrompts=1",
            "PreferredAuthentications=password",
        ] {
            assert!(seen[1].args.contains(option), "{option}: {}", seen[1].args);
        }
        assert!(!seen[1].args.contains("BatchMode=yes"), "{}", seen[1].args);
        assert_eq!(seen[1].require, "force");
        assert_eq!(seen[1].value, "hunter2");
        assert!(!seen[1].args.contains("hunter2"), "never in an argument");
        assert_eq!(source.asked(), ["Password for control22: "]);

        // The next command, and one through `run_via`, go straight to the password connection.
        runner.run(&target, &["true"], None).unwrap();
        runner.run_via(&["control22"], &["true"], None).unwrap();
        let seen = calls(&log);
        assert_eq!(seen.len(), 4, "no silent connection again");
        assert!(seen[2..].iter().all(|c| c.args.contains("BatchMode=no")));
        assert_eq!(source.asked().len(), 1, "asked once");
    }

    /// The host's variable is used and the person is not asked.
    #[test]
    fn the_variable_of_the_host_stands_in_for_the_prompt() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let (ssh, log) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", WANTS_PASSWORD);
        let source = Scripted::new(&[("NICO_PRE_SSH_PASSWORD_7_243_86_129", "hunter2")], &[]);
        let runner = password_runner(&ssh, &source);
        let out = runner
            .run(&Target::Ssh("7.243.86.129".to_string()), &["true"], None)
            .unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        assert!(source.asked().is_empty());
        assert_eq!(calls(&log).len(), 2);
    }

    /// With no variable and nobody to ask, the failure says which variable would have served, and
    /// nothing is tried a second time.
    #[test]
    fn with_no_password_to_give_the_failure_names_the_variable() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let (ssh, log) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", WANTS_PASSWORD);
        let source = Scripted::new(&[], &[]);
        let err = password_runner(&ssh, &source)
            .run(&Target::Ssh("bmc-a.site1".to_string()), &["true"], None)
            .unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, RunError::Ssh { .. }), "{text}");
        assert!(text.contains("NICO_PRE_SSH_PASSWORD_BMC_A_SITE1"), "{text}");
        assert!(
            text.contains("Permission denied"),
            "ssh's own message stays: {text}"
        );
        assert_eq!(calls(&log).len(), 1);
    }

    /// A password the host refuses is asked for once more at once, for a typing mistake: the
    /// command gets its answer, the second question says the last one was not accepted, and the
    /// wrong password is not in the output.
    #[test]
    fn a_refused_password_is_asked_for_once_more() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let (ssh, log) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", WANTS_PASSWORD);
        let source = Scripted::new(&[], &["wrong", "hunter2"]);
        let runner = password_runner(&ssh, &source);
        let target = Target::Ssh("control22".to_string());

        let out = runner.run(&target, &["true"], None).unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        assert_eq!(
            source.asked(),
            [
                "Password for control22: ",
                "Password for control22 (the last one was not accepted): "
            ]
        );
        assert_eq!(
            calls(&log).len(),
            3,
            "the silent connection, the refused try and the second try"
        );

        // The password that worked is kept: the next command does not ask.
        runner.run(&target, &["true"], None).unwrap();
        assert_eq!(source.asked().len(), 2);
    }

    /// Two refusals end it for the run: the second is reported at once, the command fails with
    /// the message, and a later command to the host is not asked about at all, so a wrong password
    /// is tried twice, not once per check.
    #[test]
    fn a_host_that_refused_twice_is_not_asked_again() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let (ssh, log) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", WANTS_PASSWORD);
        let source = Scripted::new(&[], &["wrong", "wrong2", "hunter2"]);
        let runner = password_runner(&ssh, &source);
        let target = Target::Ssh("control22".to_string());

        let err = runner
            .run(&target, &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "the password for control22 was not accepted; it is not asked for again in this run"
            ),
            "{err}"
        );
        assert!(!err.contains("wrong"), "{err}");
        assert_eq!(calls(&log).len(), 3, "the silent connection and two tries");

        let err = runner
            .run(&target, &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("was not accepted earlier in this run"),
            "{err}"
        );
        assert_eq!(source.asked().len(), 2, "not asked a third time");
        assert_eq!(calls(&log).len(), 4, "only the silent connection");
    }

    /// A value from the variable that the host refuses is not retried: a second try with the same
    /// value cannot differ, and an account may lock.
    #[test]
    fn a_refused_variable_is_not_tried_again() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let (ssh, log) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", WANTS_PASSWORD);
        let source = Scripted::new(&[("NICO_PRE_SSH_PASSWORD_CONTROL22", "wrong")], &[]);
        let runner = password_runner(&ssh, &source);
        let target = Target::Ssh("control22".to_string());

        let err = runner
            .run(&target, &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("was not accepted"), "{err}");
        assert_eq!(calls(&log).len(), 2, "the silent connection and one try");
        let err = runner
            .run(&target, &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("was not accepted earlier in this run"),
            "{err}"
        );
        assert_eq!(calls(&log).len(), 3, "only the silent connection");
        assert!(source.asked().is_empty());
    }

    /// A password typed for a user is offered for the next host of that user, whether the user is
    /// in the destination or comes from the config (`ssh -G`), and not for another user.
    #[test]
    fn a_typed_password_is_offered_for_the_next_host_of_the_same_user() {
        use crate::sshauth::Scripted;

        let pairs = [
            ("nicouser@control22", "nicouser@control33"),
            ("control22", "control33"),
        ];
        for (first, second) in pairs {
            let dir = tempfile::tempdir().unwrap();
            let (ssh, _) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", WANTS_PASSWORD);
            let source = Scripted::new(&[], &["hunter2", "", ""]);
            let runner = password_runner(&ssh, &source);
            runner
                .run(&Target::Ssh(first.to_string()), &["true"], None)
                .unwrap();
            let out = runner
                .run(&Target::Ssh(second.to_string()), &["true"], None)
                .unwrap();
            assert_eq!(out.stdout_text().trim(), "hello", "{first} {second}");
            let asked = source.asked();
            assert_eq!(
                asked[1],
                format!("Password for {second} (Enter = the one typed for {first}): ")
            );

            // Another user is not offered it, and the empty answer is then no password.
            let err = runner
                .run(&Target::Ssh("other@control44".to_string()), &["true"], None)
                .unwrap_err();
            assert_eq!(source.asked()[2], "Password for other@control44: ");
            assert!(err.to_string().contains("wants a password"), "{err}");
        }
    }

    /// An `ssh` older than 8.4 would ask on the terminal whatever it is told, so nothing is asked
    /// and the failure says why; the same where the version cannot be read.
    #[test]
    fn an_ssh_that_cannot_be_given_the_password_is_not_asked_for_one() {
        use crate::sshauth::Scripted;

        for version in ["OpenSSH_8.2p1, OpenSSL 1.1.1", "Dropbear v2022.83", ""] {
            let dir = tempfile::tempdir().unwrap();
            let (ssh, log) = password_host(dir.path(), version, "hunter2", WANTS_PASSWORD);
            let source = Scripted::new(&[], &["hunter2"]);
            let err = password_runner(&ssh, &source)
                .run(&Target::Ssh("control22".to_string()), &["true"], None)
                .unwrap_err();
            assert!(
                err.to_string().contains("OpenSSH 8.4"),
                "{version:?}: {err}"
            );
            assert!(source.asked().is_empty(), "{version:?}");
            assert_eq!(calls(&log).len(), 1, "{version:?}");
        }
    }

    /// OpenSSH 8.4 is the first that can be made to ask for a password through the helper: it and
    /// every later one are given the password, the one before is not.
    #[test]
    fn openssh_8_4_and_later_are_given_the_password() {
        use crate::sshauth::Scripted;

        for (version, given) in [
            ("OpenSSH_8.3p1, OpenSSL 1.1.1", false),
            ("OpenSSH_8.4p1, OpenSSL 1.1.1", true),
            ("OpenSSH_8.9p1 Ubuntu-3ubuntu0.10, OpenSSL 3.0.2", true),
            ("OpenSSH_10.0p2, OpenSSL 3.5.0", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (ssh, _) = password_host(dir.path(), version, "hunter2", WANTS_PASSWORD);
            let source = Scripted::new(&[], &["hunter2"]);
            let out = password_runner(&ssh, &source).run(
                &Target::Ssh("control22".to_string()),
                &["true"],
                None,
            );
            assert_eq!(out.is_ok(), given, "{version}: {out:?}");
        }
    }

    /// Only a host that wants a password gets one: a refused connection and a host that lists
    /// only keys end as they did, with nobody asked. (A host key is its own question, below.)
    #[test]
    fn a_failure_that_is_not_a_password_is_not_met_with_a_prompt() {
        use crate::sshauth::Scripted;

        for refusal in [
            "ssh: connect to host h port 22: Connection refused",
            "h: Permission denied (publickey).",
            // The inner hop of a nested `ssh` refused: that is its failure, not the first hop's.
            "ubuntu@dpu1: Permission denied (publickey,password).",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (ssh, log) = password_host(dir.path(), "OpenSSH_9.6p1", "hunter2", refusal);
            let source = Scripted::new(&[], &["hunter2"]);
            let err = password_runner(&ssh, &source)
                .run(&Target::Ssh("control22".to_string()), &["true"], None)
                .unwrap_err();
            assert!(err.to_string().contains(refusal), "{err}");
            assert!(source.asked().is_empty(), "{refusal}");
            assert_eq!(calls(&log).len(), 1, "{refusal}");
        }
    }

    /// What the stand-ins for a host whose key is not known leave behind.
    struct KeyHost {
        ssh: PathBuf,
        keygen: PathBuf,
        /// The `known_hosts` the user has, which `ssh -G` names.
        known_hosts: PathBuf,
        /// One line for each connection, `learn <host>` or `connect <host>`, in order.
        log: PathBuf,
    }

    impl KeyHost {
        /// The stand-in `ssh`: `-G` names `known_hosts`; a connection with `-N` is the one that
        /// only learns the key, and writes `<host> ssh-ed25519 AAAAKEY<host>` to the file it is
        /// given; any other connection succeeds when `known_hosts` has the host, and else ends
        /// with `unknown` as its message. With `password`, the host then also wants one.
        fn new(dir: &Path, unknown: &str, password: bool) -> Self {
            let known_hosts = dir.join("known_hosts");
            let log = dir.join("calls");
            let wants = if password {
                r#"[ "$(cat "${NICO_PRE_ASKPASS_FILE:-/dev/null}" 2>/dev/null)" = hunter2 ] || { echo 'h: Permission denied (publickey,password).' >&2; exit 255; }"#
            } else {
                ":"
            };
            let body = r#"
[ "$1" = -V ] && { echo 'OpenSSH_9.6p1' >&2; exit 0; }
[ "$1" = -G ] && { for last; do :; done; echo 'user nicouser'; echo "hostname $last"; echo 'userknownhostsfile @KNOWN@'; exit 0; }
prev=; dest=; for a in "$@"; do [ "$prev" = -- ] && dest=$a; prev=$a; done
case " $* " in *" -N "*)
  for a in "$@"; do case "$a" in UserKnownHostsFile=*) f=${a#UserKnownHostsFile=}; f=${f#\"}; f=${f%\"};; esac; done
  echo "learn $dest" >> 'LOG'
  echo "$*" > 'LOG.args'
  printf '%s ssh-ed25519 AAAAKEY%s\n' "$dest" "$dest" > "$f"
  echo 'h: Permission denied (publickey).' >&2; exit 255;;
esac
echo "connect $dest" >> 'LOG'
grep -q "^$dest ssh-ed25519 " '@KNOWN@' 2>/dev/null || { echo '@UNKNOWN@' >&2; exit 255; }
WANTS
echo hello; REPORT"#
                .replace("@KNOWN@", &known_hosts.to_string_lossy())
                .replace("LOG", &log.to_string_lossy())
                .replace("@UNKNOWN@", unknown)
                .replace("WANTS", wants)
                .replace("REPORT", &report(0));
            let keygen = dir.join("ssh-keygen");
            write_script(&keygen, r#"echo "256 SHA256:FAKEPRINT host (ED25519)""#);
            Self {
                ssh: fake_ssh(dir, &body),
                keygen,
                known_hosts,
                log,
            }
        }

        fn runner(&self, source: &Arc<crate::sshauth::Scripted>) -> Runner {
            password_runner(&self.ssh, source).with_ssh_keygen_program(&self.keygen)
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn known(&self) -> String {
            std::fs::read_to_string(&self.known_hosts).unwrap_or_default()
        }
    }

    const UNKNOWN_KEY: &str = "Host key verification failed.";

    /// A host whose key is not known: the key is read, its fingerprint shown, and on a yes exactly
    /// that key is added to the user's `known_hosts` and the command then runs.
    #[test]
    fn an_unknown_host_key_is_shown_and_trusted_on_a_yes() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let host = KeyHost::new(dir.path(), UNKNOWN_KEY, false);
        let source = Scripted::with_decisions(&[], &[], &["y"]);
        let out = host
            .runner(&source)
            .run(&Target::Ssh("control22".to_string()), &["true"], None)
            .unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        assert_eq!(
            host.calls(),
            ["connect control22", "learn control22", "connect control22"]
        );
        assert_eq!(host.known(), "control22 ssh-ed25519 AAAAKEYcontrol22\n");
        // The connection that reads the key authenticates nothing and runs nothing, and puts the
        // key in a file of its own, not the user's.
        let args = std::fs::read_to_string(format!("{}.args", host.log.display())).unwrap();
        for option in [
            "-N",
            "BatchMode=yes",
            "StrictHostKeyChecking=no",
            "GlobalKnownHostsFile=/dev/null",
            "PreferredAuthentications=nico-pre-learn-host-key",
            "-- control22",
        ] {
            assert!(args.contains(option), "{option}: {args}");
        }
        assert!(
            !args.contains(&host.known_hosts.to_string_lossy().into_owned()),
            "the user's file is written only after the yes: {args}"
        );
        let asked = source.confirmed();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].contains("control22"), "{}", asked[0]);
        assert!(
            asked[0].contains("ED25519 SHA256:FAKEPRINT"),
            "{}",
            asked[0]
        );
    }

    /// A no ends the host's checks with the reason, adds nothing to `known_hosts`, and is not asked
    /// again in the run, nor is the host connected to to learn its key again.
    #[test]
    fn a_refused_host_key_is_not_added_and_not_asked_again() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let host = KeyHost::new(dir.path(), UNKNOWN_KEY, false);
        let source = Scripted::with_decisions(&[], &[], &["n"]);
        let runner = host.runner(&source);
        let target = Target::Ssh("control22".to_string());
        for _ in 0..2 {
            let err = runner.run(&target, &["true"], None).unwrap_err();
            assert!(err.to_string().contains("was not trusted"), "{err}");
            assert!(
                err.to_string().contains("Host key verification failed"),
                "ssh's message stays: {err}"
            );
        }
        assert_eq!(host.known(), "");
        assert_eq!(source.confirmed().len(), 1, "asked once");
        assert_eq!(
            host.calls(),
            ["connect control22", "learn control22", "connect control22"],
            "the second command only tried the connection"
        );
    }

    /// "a" trusts this host and every one after it without another question.
    #[test]
    fn all_trusts_every_host_after_it() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let host = KeyHost::new(dir.path(), UNKNOWN_KEY, false);
        let source = Scripted::with_decisions(&[], &[], &["a"]);
        let runner = host.runner(&source);
        for name in ["control22", "control33"] {
            runner
                .run(&Target::Ssh(name.to_string()), &["true"], None)
                .unwrap();
        }
        assert_eq!(source.confirmed().len(), 1);
        assert_eq!(
            host.known(),
            "control22 ssh-ed25519 AAAAKEYcontrol22\ncontrol33 ssh-ed25519 AAAAKEYcontrol33\n"
        );
    }

    /// `--accept-new-host-keys` trusts without a question, and a run with nobody to ask and no
    /// flag trusts nothing and says what to do, with the fingerprint to check.
    #[test]
    fn the_flag_trusts_without_asking_and_nobody_to_ask_trusts_nothing() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let host = KeyHost::new(dir.path(), UNKNOWN_KEY, false);
        let source = Scripted::with_decisions(&[], &[], &[]);
        let target = Target::Ssh("control22".to_string());

        let err = host
            .runner(&source)
            .run(&target, &["true"], None)
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("--accept-new-host-keys"), "{text}");
        assert!(text.contains("ED25519 SHA256:FAKEPRINT"), "{text}");
        assert_eq!(host.known(), "");

        let out = host
            .runner(&source)
            .with_accept_new_host_keys(true)
            .run(&target, &["true"], None)
            .unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        assert_eq!(host.known(), "control22 ssh-ed25519 AAAAKEYcontrol22\n");
        assert_eq!(source.confirmed().len(), 1, "only the first run asked");
    }

    /// A key that changed is never offered, with the flag or without it: nothing is read from the
    /// host, nobody is asked, and the failure says why.
    #[test]
    fn a_changed_host_key_is_never_trusted() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let changed =
            "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! Host key verification failed.";
        let host = KeyHost::new(dir.path(), changed, false);
        let source = Scripted::with_decisions(&[], &[], &["y"]);
        for flag in [false, true] {
            let err = host
                .runner(&source)
                .with_accept_new_host_keys(flag)
                .run(&Target::Ssh("control22".to_string()), &["true"], None)
                .unwrap_err();
            assert!(err.to_string().contains("not the one on record"), "{err}");
        }
        assert!(source.confirmed().is_empty());
        assert_eq!(host.known(), "");
        assert_eq!(host.calls(), ["connect control22", "connect control22"]);
    }

    /// Without a fingerprint to show, the key is not offered for trust.
    #[test]
    fn a_key_whose_fingerprint_cannot_be_shown_is_not_offered() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let host = KeyHost::new(dir.path(), UNKNOWN_KEY, false);
        let source = Scripted::with_decisions(&[], &[], &["y"]);
        let err = host
            .runner(&source)
            .with_ssh_keygen_program("false")
            .with_accept_new_host_keys(true)
            .run(&Target::Ssh("control22".to_string()), &["true"], None)
            .unwrap_err();
        assert!(
            err.to_string().contains("cannot show the fingerprint"),
            "{err}"
        );
        assert!(source.confirmed().is_empty());
        assert_eq!(host.known(), "");
    }

    /// A host that is new and wants a password: the key first, then the password.
    #[test]
    fn a_new_host_that_wants_a_password_gets_the_key_question_then_the_password() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let host = KeyHost::new(dir.path(), UNKNOWN_KEY, true);
        let source = Scripted::with_decisions(&[], &["hunter2"], &["y"]);
        let out = host
            .runner(&source)
            .run(&Target::Ssh("control22".to_string()), &["true"], None)
            .unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        assert_eq!(
            host.calls(),
            [
                "connect control22",
                "learn control22",
                "connect control22",
                "connect control22"
            ]
        );
        assert_eq!(source.confirmed().len(), 1);
        assert_eq!(source.asked(), ["Password for control22: "]);
    }

    /// Quoting leaves plain words alone and makes anything else one word.
    #[test]
    fn shell_quote_cases() {
        for (arg, quoted) in [
            ("vtysh", "vtysh"),
            ("-c", "-c"),
            ("show bgp summary json", "'show bgp summary json'"),
            ("", "''"),
            ("a;b", "'a;b'"),
            ("$HOME", "'$HOME'"),
            ("it's", r"'it'\''s'"),
        ] {
            assert_eq!(shell_quote(arg), quoted, "{arg:?}");
        }
    }

    /// The password reaches `ssh` as the path of a file, not in its environment. A direct
    /// connection names no login for the helper (one prompt, whatever its shape); through a jump
    /// host the helper is told the login it may answer for, the host key alias in place of the host
    /// where there is one; a jumped login that cannot be told is given no password.
    #[test]
    fn the_password_is_in_a_file_and_not_in_the_environment() {
        use crate::sshauth::Scripted;

        for (resolved, bound) in [
            ("echo 'hostname control22.example'", Some("")),
            (
                "echo 'hostname control22.example'; echo 'proxyjump jump'",
                Some("nicouser@control22.example"),
            ),
            (
                "echo 'hostname 10.0.0.9'; echo 'hostkeyalias control22'; echo 'proxycommand ssh -W %h:%p jump'",
                Some("nicouser@control22"),
            ),
            ("echo 'proxyjump jump'", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("calls");
            let body = r#"
[ "$1" = -V ] && { echo 'OpenSSH_9.6p1' >&2; exit 0; }
[ "$1" = -G ] && { for last; do :; done; [ "$last" = control22 ] || { echo 'user nicouser'; echo "hostname $last"; exit 0; }; echo 'user nicouser'; RESOLVED; exit 0; }
printf 'for=%s secret_in_env=%s mode=%s\n' "${NICO_PRE_ASKPASS_FOR:-}" "$(env | grep -c hunter2)" "$(ls -l "${NICO_PRE_ASKPASS_FILE:-/dev/null}" | cut -c1-10)" >> 'LOG'
if [ "$(cat "${NICO_PRE_ASKPASS_FILE:-/dev/null}" 2>/dev/null)" = hunter2 ]; then echo hello; REPORT; else echo 'control22: Permission denied (publickey,password).' >&2; exit 255; fi"#
                .replace("LOG", &log.to_string_lossy())
                .replace("RESOLVED", resolved)
                .replace("REPORT", &report(0));
            let ssh = fake_ssh(dir.path(), &body);
            let source = Scripted::new(&[], &["hunter2"]);
            let result = password_runner(&ssh, &source).run(
                &Target::Ssh("control22".to_string()),
                &["true"],
                None,
            );
            let calls = std::fs::read_to_string(&log).unwrap_or_default();
            let Some(bound) = bound else {
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("the login to answer for cannot be told"),
                    "{err}"
                );
                assert!(
                    !calls.contains("mode=-rw"),
                    "no password was given: {calls}"
                );
                continue;
            };
            assert_eq!(result.unwrap().status, 0, "{resolved}");
            let with_password: Vec<&str> =
                calls.lines().filter(|l| l.contains("mode=-rw")).collect();
            assert_eq!(with_password.len(), 1, "{calls}");
            let line = with_password[0];
            assert!(
                line.contains(&format!("for={bound} ")),
                "{resolved}: {line}"
            );
            assert!(line.contains("secret_in_env=0"), "{line}");
            assert!(line.contains("mode=-rw-------"), "{line}");
        }
    }

    /// What a runner makes of the login and the names of the first hop.
    #[test]
    fn the_login_and_the_first_hop_names_come_from_ssh_g() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(
            dir.path(),
            r#"[ "$1" = -G ] && { echo 'user nicouser'; echo 'hostname 7.243.86.129'; echo 'port 22'; exit 0; }; exit 255"#,
        );
        let runner = Runner::default().with_ssh_program(ssh);
        assert_eq!(
            runner.ssh_login("control22").as_deref(),
            Some("nicouser@7.243.86.129")
        );
        assert_eq!(
            runner.ssh_login("admin@control22").as_deref(),
            Some("admin@7.243.86.129")
        );
        assert_eq!(
            runner.first_hop_names("admin@control22"),
            ["control22", "7.243.86.129"]
        );
    }

    /// A key recorded for the host while the person was asked is kept: the same key needs no
    /// append, a different one is an error, other hosts do not matter, and no file is no key.
    #[test]
    fn a_key_recorded_while_the_person_was_asked_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(
            dir.path(),
            r#"[ "$1" = -G ] && { echo 'user nicouser'; echo 'hostname control22'; echo 'port 22'; exit 0; }; exit 255"#,
        );
        let keygen = dir.path().join("ssh-keygen");
        write_script(
            &keygen,
            r##"if [ "$1" = -F ]; then
  if grep -q "^$2 " "$4" 2>/dev/null; then echo "# Host $2 found: line 1"; grep "^$2 " "$4"; exit 0; fi
  exit 1
fi
echo "256 SHA256:FAKEPRINT host (ED25519)""##,
        );
        let runner = Runner::default()
            .with_ssh_program(ssh)
            .with_ssh_keygen_program(&keygen);
        let known = dir.path().join("known_hosts");
        let learned = "control22 ssh-ed25519 AAAAKEYcontrol22\n";
        let check =
            || runner.key_already_recorded("control22", std::slice::from_ref(&known), learned);

        assert_eq!(check(), Ok(false), "no file");
        std::fs::write(&known, "other ssh-ed25519 AAAAKEYother\n").unwrap();
        assert_eq!(check(), Ok(false), "another host only");
        std::fs::write(&known, "control22 ssh-ed25519 AAAAKEYcontrol22\n").unwrap();
        assert_eq!(check(), Ok(true), "the same key");
        std::fs::write(&known, "control22 ssh-ed25519 AAAAOTHERKEY\n").unwrap();
        let err = check().unwrap_err();
        assert!(
            err.contains("records a different key for control22"),
            "{err}"
        );
    }

    /// A host key alias is what known_hosts holds the host under; an `ssh-keygen` that fails is
    /// not read as a host with no entry, and one that finds none is.
    #[test]
    fn the_alias_is_looked_up_and_a_failed_keygen_is_not_a_no_match() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(
            dir.path(),
            r#"[ "$1" = -G ] && { echo 'user nicouser'; echo 'hostname 10.0.0.9'; echo 'hostkeyalias lab-cp1'; echo 'port 2222'; exit 0; }; exit 255"#,
        );
        let keygen = dir.path().join("ssh-keygen");
        write_script(
            &keygen,
            &r##"[ "$1" = -F ] || exit 2
[ -f "$FAIL" ] && exit 2
if grep -qF "$2 " "$4" 2>/dev/null; then echo "# Host $2 found: line 1"; grep -F "$2 " "$4"; exit 0; fi
exit 1"##
                .replace("$FAIL", &dir.path().join("fail").to_string_lossy()),
        );
        let runner = Runner::default()
            .with_ssh_program(ssh)
            .with_ssh_keygen_program(&keygen);
        let known = dir.path().join("known_hosts");
        let learned = "lab-cp1 ssh-ed25519 AAAAKEY\n";
        let check = || runner.key_already_recorded("lab", std::slice::from_ref(&known), learned);

        std::fs::write(&known, "10.0.0.9 ssh-ed25519 AAAAKEY\n").unwrap();
        assert_eq!(check(), Ok(false), "the address is not the alias: no entry");
        std::fs::write(&known, "lab-cp1 ssh-ed25519 AAAAKEY\n").unwrap();
        assert_eq!(check(), Ok(true), "the alias as it is");
        std::fs::write(&known, "[lab-cp1]:2222 ssh-ed25519 AAAAOTHER\n").unwrap();
        assert!(check().unwrap_err().contains("records a different key"));
        std::fs::write(dir.path().join("fail"), "").unwrap();
        let err = check().unwrap_err();
        assert!(
            err.contains("`ssh-keygen -F` failed or did not finish"),
            "{err}"
        );
        assert!(err.contains("nothing was added"), "{err}");
    }

    /// The host's refusal says which password method it offers, and the connection with the
    /// password is held to that one: `password` when both are listed, `keyboard-interactive` when
    /// only it is; before a refusal has said, both. On a jumped connection that needs
    /// keyboard-interactive, an OpenSSH that does not name the login in its prompt (8.4) is told
    /// so, and no password is given.
    #[test]
    fn the_password_connection_is_held_to_one_method() {
        use crate::sshauth::Scripted;

        for (methods, version, jumped, want) in [
            (
                "publickey,password,keyboard-interactive",
                "9.6",
                false,
                "=password --",
            ),
            (
                "publickey,keyboard-interactive",
                "9.6",
                false,
                "=keyboard-interactive --",
            ),
            (
                "publickey,keyboard-interactive",
                "9.6",
                true,
                "=keyboard-interactive --",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("args");
            let proxy = if jumped {
                "echo 'proxyjump jump'; "
            } else {
                ""
            };
            let body = format!(
                r#"
[ "$1" = -V ] && {{ echo 'OpenSSH_{version}p1' >&2; exit 0; }}
[ "$1" = -G ] && {{ for last; do :; done; [ "$last" = control22 ] || {{ echo 'user nicouser'; echo "hostname $last"; exit 0; }}; echo 'user nicouser'; echo 'hostname control22.example'; {proxy}exit 0; }}
if [ -n "${{NICO_PRE_ASKPASS_FILE:-}}" ]; then echo "$*" >> '{log}'; echo hello; {report}; else echo 'control22.example: Permission denied ({methods}).' >&2; exit 255; fi"#,
                log = log.display(),
                report = report(0)
            );
            let ssh = fake_ssh(dir.path(), &body);
            let source = Scripted::new(&[], &["hunter2"]);
            let out = password_runner(&ssh, &source)
                .run(&Target::Ssh("control22".to_string()), &["true"], None)
                .unwrap();
            assert_eq!(out.status, 0);
            let args = std::fs::read_to_string(&log).unwrap();
            assert!(
                args.contains(&format!("PreferredAuthentications{want}")),
                "{methods}: {args}"
            );
        }

        // OpenSSH 8.4 asks a jumped keyboard-interactive login as a bare `Password:`: not answered.
        let dir = tempfile::tempdir().unwrap();
        let body = r#"
[ "$1" = -V ] && { echo 'OpenSSH_8.4p1' >&2; exit 0; }
[ "$1" = -G ] && { echo 'user nicouser'; echo 'hostname control22.example'; echo 'proxyjump jump'; exit 0; }
echo 'control22.example: Permission denied (publickey,keyboard-interactive).' >&2; exit 255"#;
        let ssh = fake_ssh(dir.path(), body);
        let source = Scripted::new(&[], &["hunter2"]);
        let err = password_runner(&ssh, &source)
            .run(&Target::Ssh("control22".to_string()), &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs OpenSSH 8.5 or later"), "{err}");
    }

    /// A key recorded for the host in the second file (`known_hosts2`) is looked for too, and a host
    /// name `ssh -G` does not give is an error, not "no key".
    #[test]
    fn the_second_known_hosts_file_is_looked_in_and_an_unknown_host_stops() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(
            dir.path(),
            r#"[ "$1" = -G ] && { echo 'user nicouser'; echo 'hostname control22'; echo 'port 22'; exit 0; }; exit 255"#,
        );
        let keygen = dir.path().join("ssh-keygen");
        write_script(
            &keygen,
            r##"[ "$1" = -F ] || exit 2
if grep -qF "$2 " "$4" 2>/dev/null; then echo "# Host $2 found: line 1"; grep -F "$2 " "$4"; exit 0; fi
exit 1"##,
        );
        let runner = Runner::default()
            .with_ssh_program(ssh)
            .with_ssh_keygen_program(&keygen);
        let (first, second) = (
            dir.path().join("known_hosts"),
            dir.path().join("known_hosts2"),
        );
        std::fs::write(&first, "other ssh-ed25519 AAAAKEYother\n").unwrap();
        std::fs::write(&second, "control22 ssh-ed25519 AAAAOTHERKEY\n").unwrap();
        let both = [first, second];
        let err = runner
            .key_already_recorded(
                "control22",
                &both,
                "control22 ssh-ed25519 AAAAKEYcontrol22\n",
            )
            .unwrap_err();
        assert!(
            err.contains("records a different key for control22"),
            "{err}"
        );
        assert!(err.contains("known_hosts2"), "{err}");

        let no_host = dir.path().join("ssh-nohost");
        write_script(
            &no_host,
            r#"[ "$1" = -G ] && { echo 'user nicouser'; exit 0; }; exit 255"#,
        );
        let blind = Runner::default()
            .with_ssh_program(no_host)
            .with_ssh_keygen_program(&keygen);
        let err = blind
            .key_already_recorded("control22", &both, "control22 ssh-ed25519 AAAAKEY\n")
            .unwrap_err();
        assert!(err.contains("could not tell the host name"), "{err}");
    }

    /// A jump host that would show the destination's own login in the password prompt (the same
    /// host, the same or no user; the prompt has no port) is refused; another user or host is not.
    #[test]
    fn a_jump_host_with_the_destinations_login_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let login = "nicouser@control22.example";
        // `ssh -G` as a config would answer it: `control22` and `jumpalias` are aliases of the same
        // host, any other name is itself, and a `user@` in the argument is the user.
        let body = |jump: &str| {
            format!(
                r#"[ "$1" = -G ] && {{ for last; do :; done
case "$last" in *@*) u=${{last%%@*}}; d=${{last#*@}};; *) u=nicouser; d=$last;; esac
case "$d" in control22|jumpalias) h=control22.example;; *) h=$d;; esac
echo "user $u"; echo "hostname $h"
[ "$d" = control22 ] && echo 'proxyjump {jump}'
exit 0; }}; exit 255"#
            )
        };
        for (jump, shares) in [
            ("control22.example:2222", true),
            ("nicouser@control22.example:2222", true),
            ("other@control22.example:2222", false),
            ("jump.example", false),
            ("jump.example,nicouser@control22.example", true),
            ("ssh://nicouser@[control22.example]:2200", true),
            // An alias that resolves to the destination's host and user is the same login.
            ("jumpalias", true),
            ("other@jumpalias", false),
        ] {
            let ssh = fake_ssh(dir.path(), &body(jump));
            let runner = Runner::default().with_ssh_program(ssh);
            assert_eq!(
                runner.jump_shares_login("control22", login),
                shares,
                "{jump}"
            );
        }
        // No jump, and a hop that cannot be resolved (taken as the same).
        let ssh = fake_ssh(dir.path(), &body("").replace("echo 'proxyjump '", ":"));
        let runner = Runner::default().with_ssh_program(ssh);
        assert!(!runner.jump_shares_login("control22", login), "no jump");
        let ssh = fake_ssh(
            dir.path(),
            r#"[ "$1" = -G ] && { for last; do :; done; [ "$last" = control22 ] && { echo 'user nicouser'; echo 'proxyjump jumpx'; exit 0; }; exit 1; }; exit 255"#,
        );
        let runner = Runner::default().with_ssh_program(ssh);
        assert!(
            runner.jump_shares_login("control22", login),
            "unresolved hop"
        );
    }

    /// A host that wanted a password and takes keys now: the cached password is dropped without
    /// counting as refused, and the command runs the way it would for a host never tried.
    #[test]
    fn a_host_that_stops_offering_a_password_falls_back_to_keys() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        let body = format!(
            r#"
[ "$1" = -V ] && {{ echo 'OpenSSH_9.6p1' >&2; exit 0; }}
[ "$1" = -G ] && {{ echo 'user nicouser'; echo 'hostname control22.example'; exit 0; }}
if [ -n "${{NICO_PRE_ASKPASS_FILE:-}}" ]; then
  if [ -e '{keys}' ]; then echo 'control22.example: Permission denied (publickey).' >&2; exit 255; fi
  echo hello; {report}
else
  if [ -e '{keys}' ]; then echo hello-by-key; {report}; exit 0; fi
  echo 'control22.example: Permission denied (publickey,password).' >&2; exit 255
fi"#,
            keys = keys.display(),
            report = report(0)
        );
        let ssh = fake_ssh(dir.path(), &body);
        let source = Scripted::new(&[], &["hunter2"]);
        let runner = password_runner(&ssh, &source);
        let target = Target::Ssh("control22".to_string());

        let out = runner.run(&target, &["true"], None).unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        std::fs::write(&keys, "").unwrap();
        let out = runner.run(&target, &["true"], None).unwrap();
        assert_eq!(out.stdout_text().trim(), "hello-by-key");
        // Not asked again, and not counted as a refusal.
        assert_eq!(source.asked().len(), 1, "{:?}", source.asked());
        assert!(!runner.credentials.exhausted("control22"));
    }

    /// A `ProxyCommand` that is `ssh` can show the destination's prompt. The login it makes is
    /// what `ssh -G` resolves over the command's own arguments (so OpenSSH's rules for `-l`,
    /// `-o User=` and a `user@` decide the user), refused when it is the destination's or cannot be
    /// told; another program in its place is not read.
    #[test]
    fn a_proxy_command_that_is_ssh_to_the_destination_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let login = "nicouser@control22.example";
        // A stand-in for `ssh -G` as OpenSSH answers it: the first of `-l X` and `-oUser=X` is the
        // user, else the `user@` of the host (the last word); `control22` and `jumpalias` are
        // aliases of one host, any other name is itself; no host is no answer. The destination
        // (`control22`) has the `ProxyCommand` given.
        let body = |command: &str| {
            format!(
                r#"[ "$1" = -G ] && {{
shift; u=; host=; skip=
for a in "$@"; do
  if [ -n "$skip" ]; then [ "$skip" = l ] && [ -z "$u" ] && u=$a; skip=; continue; fi
  case "$a" in
    -l) skip=l;; -p|-i|-F|-J) skip=x;;
    -oUser=*) [ -z "$u" ] && u=${{a#-oUser=}};;
    -*) ;;
    --) ;;
    *) host=$a;;
  esac
done
[ -n "$host" ] || exit 1
case "$host" in *@*) [ -z "$u" ] && u=${{host%%@*}}; host=${{host#*@}};; esac
[ -n "$u" ] || u=nicouser
case "$host" in control22|jumpalias) h=control22.example;; *) h=$host;; esac
echo "user $u"; echo "hostname $h"
[ "$host" = control22 ] && echo 'proxycommand {command}'
exit 0; }}; exit 255"#
            )
        };
        for (command, shares) in [
            ("ssh -W %h:%p control22.example -p 2222", true),
            ("/usr/bin/ssh -W control22.example:22 other", true),
            ("tsh proxy ssh nicouser@control22.example:22", false),
            ("nc control22.example 22", false),
            ("ssh -W %h:%p bastion.example", false),
            // An alias that resolves to the destination's host and user is the same login.
            ("ssh -W %h:%p jumpalias", true),
            ("ssh -W %h:%p -l other jumpalias", false),
            // OpenSSH's precedence, not ours: the first of `-l` and `-oUser=` wins over a `user@`.
            ("ssh -l nicouser -W %h:%p other@jumpalias", true),
            (
                "ssh -oUser=nicouser -l other -W %h:%p other@jumpalias",
                true,
            ),
            (
                "ssh -l other -oUser=nicouser -W %h:%p nicouser@jumpalias",
                false,
            ),
            ("ssh -p 2222 -W %h:%p other@jumpalias", false),
            // No host in the command, or a token that is not expanded: not told, so refused.
            ("ssh -W %h:%p", true),
            ("ssh -W %h:%p %h", true),
            // A wrapper that runs `ssh`, or a program that is not known: not told, so refused; a
            // known proxy program asks no password.
            ("env ssh -p 2222 -W %h:%p jumpalias", true),
            ("sudo ssh -W %h:%p jumpalias", true),
            ("exec ssh -W %h:%p jumpalias", true),
            ("timeout 5 ssh -W %h:%p jumpalias", true),
            ("my-proxy %h %p", true),
            ("corkscrew proxy.example 3128 %h %p", false),
            ("socat - TCP:%h:%p", false),
            // Shell syntax the arguments would be read through: not what `ssh -G` is given.
            ("ssh -l $USER -W %h:%p jumpalias", true),
            ("ssh -W %h:%p \"jumpalias\"", true),
            ("ssh -W %h:%p `echo jumpalias`", true),
            ("ssh -F ~/.ssh/proxy -W %h:%p bastion.example", true),
            ("ssh -W %h:%p bastion*", true),
        ] {
            // The probe of the destination itself (`ssh -G control22`) is the stand-in's last
            // case; the command's own arguments are what the resolver is given.
            let ssh = fake_ssh(dir.path(), &body(command));
            let runner = Runner::default().with_ssh_program(ssh);
            assert_eq!(
                runner.jump_shares_login("control22", login),
                shares,
                "{command}"
            );
        }
    }

    /// A known proxy program told to start another program (an exec mode of `socat` or `ncat`,
    /// which `nc` and `netcat` may be) is refused, since that program may be an `ssh` that asks for
    /// a password; the same program only carrying bytes is passed.
    #[test]
    fn a_proxy_command_that_starts_a_program_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let login = "nicouser@control22.example";
        for (command, refused) in [
            // socat: each address type that starts a program, in any case, with options, and as
            // either half of a dual address.
            ("socat - EXEC:/usr/bin/ssh", true),
            ("socat - exec:ssh", true),
            ("socat - EXEC:/usr/bin/ssh,pty,setsid,ctty", true),
            ("socat STDIO SYSTEM:ssh", true),
            ("socat - SHELL:ssh", true),
            ("socat -!!EXEC:/usr/bin/ssh TCP:%h:%p", true),
            ("socat TCP:%h:%p!!system:ssh -", true),
            ("socat - TCP:%h:%p", false),
            ("socat STDIO TCP4:%h:%p,connect-timeout=5", false),
            ("socat - PROXY:proxy.example:%h:%p,proxyport=3128", false),
            ("socat -d -d - OPENSSL:%h:%p,verify=1", false),
            // The value of a socat option is not an address, and does not hide one after it.
            ("socat -lp system - TCP:%h:%p", false),
            ("socat -r shell -R exec - TCP:%h:%p", false),
            ("socat -lp system - SYSTEM:ssh", true),
            ("socat -t 5 - EXEC:/usr/bin/ssh", true),
            // ncat: each exec option, short with its value apart or attached, after flags that
            // take none, and long with its value apart, after `=`, or by a prefix.
            ("ncat -e /usr/bin/ssh %h %p", true),
            ("ncat -e/usr/bin/ssh %h %p", true),
            ("ncat -ve /usr/bin/ssh %h %p", true),
            ("ncat -c ssh %h %p", true),
            ("ncat -nvc ssh %h %p", true),
            ("ncat --exec /usr/bin/ssh %h %p", true),
            ("ncat --exec=/usr/bin/ssh %h %p", true),
            ("ncat --exe /usr/bin/ssh %h %p", true),
            ("ncat --sh-exec ssh %h %p", true),
            ("ncat --lua-exec /tmp/x.lua %h %p", true),
            ("ncat %h %p -e /usr/bin/ssh", true),
            ("ncat --lua-exec-internal /tmp/x.lua %h %p", true),
            ("nc --lua-exec-int /tmp/x.lua %h %p", true),
            ("netcat --lua-exec-internal=/tmp/x.lua %h %p", true),
            // A value is skipped whatever it starts with, and a `--` that is a value does not
            // end the options.
            ("ncat -o -- -e /usr/bin/ssh %h %p", true),
            ("ncat --output -- -e /usr/bin/ssh %h %p", true),
            ("ncat -x -- -c ssh %h %p", true),
            ("ncat --hex-dump -- --exec /usr/bin/ssh %h %p", true),
            ("ncat -o -events.log %h %p", false),
            ("ncat --output -events.log %h %p", false),
            ("ncat -x -cap.hex %h %p", false),
            ("ncat --hex-dump -cap.hex %h %p", false),
            ("ncat -- %h %p", false),
            // An abbreviation of an option that takes a value takes it too; a flag, or one a flag
            // also starts with, does not, and the next word is read.
            ("ncat --out -- -e /tmp/proxy %h %p", true),
            ("ncat --hex-d -- --exec /tmp/proxy %h %p", true),
            ("nc --prox -- -c ssh %h %p", true),
            ("ncat --ssl -e /usr/bin/ssh %h %p", true),
            ("ncat --ssl-v -e /usr/bin/ssh %h %p", true),
            ("ncat --unknown -e /usr/bin/ssh %h %p", true),
            ("ncat --out -events.log %h %p", false),
            ("ncat --prox proxy.example:3128 %h %p", false),
            ("ncat --ssl %h %p", false),
            ("ncat %h %p", false),
            ("ncat -v -4 -w 5 %h %p", false),
            (
                "ncat --proxy proxy.example:3128 --proxy-type http %h %p",
                false,
            ),
            // A letter after an option that takes a value is part of that value.
            ("ncat -w5e %h %p", false),
            (
                "ncat --proxy-type=socks5 --proxy proxy.example %h %p",
                false,
            ),
            // nc and netcat may be ncat, netcat-traditional, GNU netcat or OpenBSD nc: an option
            // word that holds `e` or `c` is refused, and no word is taken for a value.
            ("nc -e /usr/bin/ssh %h %p", true),
            ("nc -x -e /tmp/proxy %h %p", true),
            ("nc -xe/tmp/proxy %h %p", true),
            ("nc -Te/tmp/proxy %h %p", true),
            ("netcat -o -- --exec=/tmp/proxy %h %p", true),
            ("nc -x proxy.example:3128 -X connect %h %p", false),
            ("nc -w 5 -v %h %p", false),
            ("netcat -c ssh %h %p", true),
            ("nc %h %p", false),
            ("nc -X connect -x proxy.example:3128 %h %p", false),
        ] {
            let ssh = fake_ssh(
                dir.path(),
                &format!(
                    "[ \"$1\" = -G ] && {{ echo 'user nicouser'; echo 'hostname control22.example'; echo 'proxycommand {command}'; exit 0; }}; exit 255"
                ),
            );
            let runner = Runner::default().with_ssh_program(ssh);
            assert_eq!(
                runner.jump_shares_login("control22", login),
                refused,
                "{command}"
            );
        }
    }

    /// The arguments given to `ssh -G` are the command's own, without `-W` and its value.
    #[test]
    fn the_arguments_of_a_proxy_command_leave_out_the_forwarding() {
        for (command, want) in [
            ("ssh -W %h:%p jump", vec!["jump"]),
            (
                "ssh -W %h:%p -p 2222 -l a jump",
                vec!["-p", "2222", "-l", "a", "jump"],
            ),
            (
                "ssh -Wx:22 -oUser=u other@jump",
                vec!["-oUser=u", "other@jump"],
            ),
            ("ssh -p 2222 jump -W x:22", vec!["-p", "2222", "jump"]),
            ("ssh -W %h:%p", vec![]),
            ("ssh", vec![]),
        ] {
            assert_eq!(proxy_command_args(command), want, "{command}");
        }
        assert_eq!(
            resolved_login("user a\nhostname h\nhostkeyalias alias\n").as_deref(),
            Some("a@alias")
        );
        assert_eq!(resolved_login("hostname h\n"), None);
    }

    /// A host whose offered methods keep changing is followed once per command, not without end:
    /// the second change is handled as a refusal, and the run ends with its error.
    #[test]
    fn a_host_whose_methods_keep_changing_is_not_followed_without_end() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("attempts");
        let body = format!(
            r#"
[ "$1" = -V ] && {{ echo 'OpenSSH_9.6p1' >&2; exit 0; }}
[ "$1" = -G ] && {{ echo 'user nicouser'; echo 'hostname control22.example'; exit 0; }}
if [ -n "${{NICO_PRE_ASKPASS_FILE:-}}" ]; then
  echo attempt >> '{log}'
  case "$*" in
    *PreferredAuthentications=password\ *) echo 'control22.example: Permission denied (publickey,keyboard-interactive).' >&2;;
    *) echo 'control22.example: Permission denied (publickey,password).' >&2;;
  esac
  exit 255
fi
echo 'control22.example: Permission denied (publickey,password,keyboard-interactive).' >&2; exit 255"#,
            log = log.display()
        );
        let ssh = fake_ssh(dir.path(), &body);
        let source = Scripted::new(&[], &["one", "two"]);
        let runner = password_runner(&ssh, &source);
        let err = runner
            .run(&Target::Ssh("control22".to_string()), &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Permission denied"), "{err}");
        let attempts = std::fs::read_to_string(&log).unwrap().lines().count();
        assert!(attempts <= 6, "{attempts} attempts");
    }

    /// A host that changed the password method it offers: the password was not tried, so it is
    /// not a refusal. The method is refreshed and the password tried again, once.
    #[test]
    fn a_method_that_changed_is_refreshed_without_a_refusal() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let body = r#"
[ "$1" = -V ] && { echo 'OpenSSH_9.6p1' >&2; exit 0; }
[ "$1" = -G ] && { echo 'user nicouser'; echo 'hostname control22.example'; exit 0; }
if [ -n "${NICO_PRE_ASKPASS_FILE:-}" ]; then
  case "$*" in
    *PreferredAuthentications=password\ *) echo 'control22.example: Permission denied (publickey,keyboard-interactive).' >&2; exit 255;;
  esac
  echo hello; REPORT; exit 0
fi
echo 'control22.example: Permission denied (publickey,password,keyboard-interactive).' >&2; exit 255"#
            .replace("REPORT", &report(0));
        let ssh = fake_ssh(dir.path(), &body);
        let source = Scripted::new(&[], &["hunter2"]);
        let runner = password_runner(&ssh, &source);
        let out = runner
            .run(&Target::Ssh("control22".to_string()), &["true"], None)
            .unwrap();
        assert_eq!(out.stdout_text().trim(), "hello");
        assert_eq!(source.asked().len(), 1, "{:?}", source.asked());
        assert!(!runner.credentials.exhausted("control22"));
        assert_eq!(
            runner.credentials.method("control22"),
            Some("keyboard-interactive")
        );
    }

    /// A password refusal that names a jump host is the jump host's: the password this host took
    /// is kept, and not forgotten as a wrong one.
    #[test]
    fn a_jump_hosts_refusal_does_not_forget_the_password() {
        use crate::sshauth::Scripted;

        let dir = tempfile::tempdir().unwrap();
        let body = r#"
[ "$1" = -V ] && { echo 'OpenSSH_9.6p1' >&2; exit 0; }
[ "$1" = -G ] && { echo 'user nicouser'; echo 'hostname control22.example'; echo 'proxyjump jump'; exit 0; }
echo 'jumpuser@jump.example: Permission denied (publickey,password).' >&2; exit 255"#;
        let ssh = fake_ssh(dir.path(), body);
        let source = Scripted::new(&[], &["hunter2", "again"]);
        let runner = password_runner(&ssh, &source);
        let err = runner
            .run(&Target::Ssh("control22".to_string()), &["true"], None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("jump.example: Permission denied"), "{err}");
        assert!(!err.contains("was not accepted"), "{err}");
        assert_eq!(source.asked().len(), 0, "{:?}", source.asked());
    }

    /// An `ssh-keygen` that does not return is stopped, and nothing is said to have been learnt.
    #[test]
    fn an_ssh_keygen_that_hangs_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let keygen = dir.path().join("ssh-keygen");
        write_script(&keygen, "sleep 30");
        let runner = Runner::default()
            .with_ssh_keygen_program(&keygen)
            .with_keygen_deadline(Duration::from_millis(200));
        let started = Instant::now();
        assert_eq!(runner.keygen_output(&[OsString::from("-l")]), None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }
}
