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
}

impl SshOptions {
    /// The runner these options describe.
    pub(crate) fn runner(&self) -> Runner {
        Runner::from_options(self.ssh_config.clone(), self.ssh_timeout)
    }
}

static SHARED: OnceLock<Runner> = OnceLock::new();

/// Sets the runner the checks use, from the command line. Set once, before a checklist runs; a
/// second call changes nothing.
pub(crate) fn configure(runner: Runner) {
    let _ = SHARED.set(runner);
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

/// The most of the output of `ssh -V` that is read.
const VERSION_CAP: usize = 4096;

/// The longest a command may be given: a day.
const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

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

    /// The time one command may run, for tests of the callers that set it.
    #[cfg(test)]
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

    /// The most each of stdout and stderr keeps; the rest is read and dropped.
    #[cfg(test)]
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
    fn run_command(
        &self,
        target: &Target,
        argv: &[&str],
        stdin: Option<&[u8]>,
        expect_report: bool,
    ) -> Result<Output, RunError> {
        // One deadline for everything this run does, the `ssh -V` that may come first included.
        let started = Instant::now();
        let (program, args, destination) =
            self.command_for(target, argv, stdin.is_some(), started + self.timeout)?;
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
                let _ = pipe.write_all(&bytes);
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
                let _ = child.kill();
                let _ = child.wait();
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
    /// on another one. `stdin_null_no` is whether to add `StdinNull=no`.
    fn ssh_args(
        &self,
        destination: &str,
        remote: &[&str],
        config: Option<&Path>,
        stdin_null_no: bool,
    ) -> Result<Vec<OsString>, RunError> {
        check_destination(destination)?;
        // `-T`: no terminal, whatever the config says (`RequestTTY force`). On a terminal the
        // remote side would echo what the runner sends on stdin back into the captured output.
        let mut args: Vec<OsString> = vec!["-T".into()];
        let mut options = vec![
            "BatchMode=yes".to_string(),
            format!("ConnectTimeout={}", self.connect_timeout_secs),
            "ServerAliveInterval=15".to_string(),
            "ServerAliveCountMax=3".to_string(),
        ];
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
                self.ssh_args(hop, &refs, None, false)?
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned()),
            );
            command = inner;
        }
        let refs: Vec<&str> = command.iter().map(String::as_str).collect();
        self.run_command(&Target::Ssh((*first).to_string()), &refs, stdin, true)
    }

    /// A runner from the command line: `--ssh-config` and `--ssh-timeout`.
    pub(crate) fn from_options(ssh_config: Option<PathBuf>, ssh_timeout_secs: Option<u32>) -> Self {
        let mut runner = Self::default();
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

    /// What `ssh -V` prints, in an environment without the variables the runner withholds from
    /// `ssh`. The program is stopped at `deadline`; whatever it printed by then is the answer.
    fn ssh_version(&self, deadline: Instant) -> [String; 2] {
        let mut command = Command::new(&self.ssh_program);
        self.set_env(&mut command);
        let Ok(mut child) = command
            .arg("-V")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return [String::new(), String::new()];
        };
        let stdout = read_capped(child.stdout.take(), VERSION_CAP);
        let stderr = read_capped(child.stderr.take(), VERSION_CAP);
        loop {
            match child.try_wait() {
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Ok(Some(_)) => break,
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        // `ssh -V` writes to stderr. A process left behind may hold the pipes: do not wait on it.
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
    }

    /// The program, its arguments and, for `ssh`, the destination.
    fn command_for(
        &self,
        target: &Target,
        argv: &[&str],
        with_stdin: bool,
        deadline: Instant,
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
                let args =
                    self.ssh_args(destination, argv, self.ssh_config.as_deref(), stdin_null_no)?;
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
    version.lines().any(line_has_stdin_null)
}

fn line_has_stdin_null(line: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix("OpenSSH_") else {
        return false;
    };
    let mut numbers = rest
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse::<u32>());
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= (8, 7),
        _ => false,
    }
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
        let _ = finished.send(());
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
        let runner = Runner::from_options(Some(PathBuf::from("/tmp/my_cfg")), Some(25))
            .with_ssh_program(&ssh);
        let out = runner
            .run(&Target::Ssh("h".to_string()), &["true"], None)
            .unwrap();
        let text = out.stdout_text();
        let args: Vec<&str> = text.lines().collect();
        assert!(args.contains(&"ConnectTimeout=25"), "{args:?}");
        assert!(args.contains(&"/tmp/my_cfg"), "{args:?}");
        let plain = Runner::from_options(None, None).with_ssh_program(&ssh);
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
}
