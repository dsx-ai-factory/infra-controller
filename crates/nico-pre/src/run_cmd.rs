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

//! `nico-pre run`: one command on another host through the same runner the checklists use, so a
//! provider can see whether the tool reaches a host with their `ssh` setup before a checklist
//! depends on it, and try a probe by hand.
//!
//! The remote command's own stdout and stderr are passed through untouched, so the output can be
//! piped; everything the tool says (the `ssh` command line that ran, the exit status, why a
//! command could not run) goes to stderr, prefixed `nico-pre:`. Every target is an `ssh`
//! destination: there is no local mode.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;

use crate::check::ExitCode;
use crate::probe::{Runner, SshOptions};
use crate::secrets;
use crate::sitedef::SecretSource;

#[derive(Args, Clone)]
pub(crate) struct RunArgs {
    /// The host to run the command on: an `ssh` `Host` alias or `user@host`
    #[arg(value_name = "DESTINATION")]
    pub(crate) destination: String,
    /// The command and its arguments, after `--`; each is passed to the remote shell quoted
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub(crate) command: Vec<String>,
    /// A host to go through before DESTINATION, each reached by `ssh` from the one before it
    /// (repeat for more); prefer `ProxyJump` in `ssh_config` unless the command must start from
    /// that host
    #[arg(long, value_name = "HOST")]
    pub(crate) via: Vec<String>,
    #[command(flatten)]
    pub(crate) ssh: SshOptions,
    /// Seconds the command may take, connecting included; default 30, at most 86400 (a longer
    /// time is the same as a day). At that point the local `ssh` is stopped; the remote command
    /// may keep running
    #[arg(long, value_name = "SECS")]
    pub(crate) timeout: Option<u64>,
    /// Send the value of this environment variable to the command on its standard input; it is not
    /// part of the command line or of anything the tool prints, but the command's own output,
    /// which may echo its input, is passed on as it is
    #[arg(long, value_name = "NAME", conflicts_with = "stdin_file")]
    pub(crate) stdin_env: Option<String>,
    /// Send the contents of this file (one trailing newline dropped) to the command on its
    /// standard input; it must be UTF-8 text and not empty once the newline is dropped
    #[arg(long, value_name = "PATH")]
    pub(crate) stdin_file: Option<PathBuf>,
}

impl RunArgs {
    /// The runner these options describe.
    pub(crate) fn runner(&self) -> Runner {
        let runner = self.ssh.runner();
        match self.timeout {
            Some(secs) => runner.with_timeout(Duration::from_secs(secs)),
            None => runner,
        }
    }
}

/// Runs the command and reports. 0: it ran and succeeded. 2: it ran and failed. 3: it could not
/// run (`ssh` failed, a timeout, a bad destination, an unreadable secret).
pub(crate) fn execute(
    args: &RunArgs,
    runner: &Runner,
    env: &dyn Fn(&str) -> Option<String>,
    cwd: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let stdin = match stdin_value(args, cwd, env) {
        Ok(stdin) => stdin,
        Err(why) => {
            let _ = writeln!(err, "nico-pre: {why}");
            return ExitCode::ToolFailure;
        }
    };
    let hops: Vec<&str> = args
        .via
        .iter()
        .map(String::as_str)
        .chain([args.destination.as_str()])
        .collect();
    let argv: Vec<&str> = args.command.iter().map(String::as_str).collect();
    // The variable that holds the secret is not passed on to `ssh`, which could send or log it.
    let runner = match &args.stdin_env {
        Some(name) => runner.clone().without_env(name),
        None => runner.clone(),
    };
    match runner.run_via(&hops, &argv, stdin.as_ref().map(|s| s.as_bytes())) {
        Ok(output) => {
            let _ = writeln!(err, "nico-pre: ran {}", output.command_line);
            // The command's bytes, as they came. A failed write is a tool failure: the output
            // was lost, whatever the command's own status says.
            let wrote_out = out.write_all(&output.stdout).and_then(|()| out.flush());
            let wrote_err = err.write_all(&output.stderr);
            if output.truncated {
                let _ = writeln!(
                    err,
                    "nico-pre: the output may be incomplete (cut at the size limit, or still being written when the command ended)"
                );
            }
            let _ = writeln!(err, "nico-pre: exit status {}", output.status);
            if let Err(why) = wrote_out.and(wrote_err) {
                let _ = writeln!(err, "nico-pre: could not write the command's output: {why}");
                ExitCode::ToolFailure
            } else if output.status == 0 {
                ExitCode::Pass
            } else {
                ExitCode::Blocked
            }
        }
        Err(why) => {
            let _ = writeln!(err, "nico-pre: could not run the command: {why}");
            ExitCode::ToolFailure
        }
    }
}

/// The value to send on standard input, read before anything runs.
fn stdin_value(
    args: &RunArgs,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, secrets::SecretError> {
    let source = match (&args.stdin_env, &args.stdin_file) {
        (Some(name), _) => SecretSource {
            from: "env".to_string(),
            path: None,
            name: Some(name.clone()),
        },
        (None, Some(path)) => SecretSource {
            from: "file".to_string(),
            path: Some(path.clone()),
            name: None,
        },
        (None, None) => return Ok(None),
    };
    secrets::resolve(&source, cwd, None, env).map(|s| Some(s.expose().to_string()))
}

#[cfg(test)]
mod tests {

    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        run: RunArgs,
    }

    fn parse(argv: &[&str]) -> Result<RunArgs, clap::Error> {
        let mut full = vec!["run"];
        full.extend_from_slice(argv);
        Wrapper::try_parse_from(full).map(|w| w.run)
    }

    fn fake_ssh(dir: &Path, body: &str) -> Runner {
        let path = dir.join("ssh");
        crate::probe::write_script(&path, body);
        Runner::default().with_ssh_program(path)
    }

    /// `body`, then the report the remote shell writes when the command ends with `status`.
    fn with_report(body: &str, status: i32) -> String {
        format!(r#"{body}; printf '\n@nico-pre-exit={status}@\n' >&2"#)
    }

    struct Ran {
        code: ExitCode,
        out: String,
        err: String,
    }

    fn run(
        argv: &[&str],
        runner: &Runner,
        env: &[(&'static str, &'static str)],
        cwd: &Path,
    ) -> Ran {
        let env = env.to_vec();
        let lookup = move |name: &str| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(
            &parse(argv).unwrap(),
            runner,
            &lookup,
            cwd,
            &mut out,
            &mut err,
        );
        Ran {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    /// The arguments: a destination, hops in order, the command after `--` with its own flags
    /// left alone; a command is required.
    #[test]
    fn the_command_line_is_parsed() {
        let a = parse(&[
            "--via",
            "cp1",
            "root@dpu1",
            "--",
            "vtysh",
            "-c",
            "show bgp summary",
        ])
        .unwrap();
        assert_eq!(a.destination, "root@dpu1");
        assert_eq!(a.via, ["cp1"]);
        assert_eq!(a.command, ["vtysh", "-c", "show bgp summary"]);
        assert!(parse(&["root@dpu1"]).is_err(), "a command is required");
        assert!(parse(&["h", "--stdin-env", "A", "--stdin-file", "f", "--", "x"]).is_err());
    }

    /// A command that ran: its output on stdout, the line that ran and the status on stderr.
    #[test]
    fn a_command_that_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let runner = fake_ssh(
            dir.path(),
            &with_report("echo remote-says-hi; echo remote-warns >&2", 0),
        );
        let r = run(&["dpu1", "--", "hostname"], &runner, &[], dir.path());
        assert_eq!(r.code, ExitCode::Pass);
        assert_eq!(r.out, "remote-says-hi\n");
        assert!(r.err.contains("remote-warns"), "{}", r.err);
        assert!(r.err.contains("nico-pre: ran "), "{}", r.err);
        assert!(r.err.contains("BatchMode=yes"), "{}", r.err);
        assert!(r.err.contains("exit status 0"), "{}", r.err);
    }

    /// A command that ran and failed is exit 2 with its status; `ssh` failing is exit 3 and
    /// says it could not run, with the Teleport hint for a refused login.
    #[test]
    fn failures_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let failed = run(
            &["dpu1", "--", "false"],
            &fake_ssh(dir.path(), &format!("{}; exit 3", with_report("true", 3))),
            &[],
            dir.path(),
        );
        assert_eq!(failed.code, ExitCode::Blocked);
        assert!(failed.err.contains("exit status 3"), "{}", failed.err);

        let unreachable = run(
            &["dpu1", "--", "true"],
            &fake_ssh(
                dir.path(),
                "echo 'Permission denied (publickey)' >&2; exit 255",
            ),
            &[],
            dir.path(),
        );
        assert_eq!(unreachable.code, ExitCode::ToolFailure);
        assert!(
            unreachable.err.contains("could not run"),
            "{}",
            unreachable.err
        );
        assert!(unreachable.err.contains("tsh login"), "{}", unreachable.err);
        assert!(
            !unreachable.err.contains("exit status"),
            "{}",
            unreachable.err
        );

        let silent = run(
            &["dpu1", "--", "true"],
            &fake_ssh(dir.path(), "exit 255"),
            &[],
            dir.path(),
        );
        assert_eq!(silent.code, ExitCode::ToolFailure);
        assert!(silent.err.contains("printed no message"), "{}", silent.err);
    }

    /// A secret for stdin comes from the environment or a file, reaches the command, and is not
    /// in anything the tool prints. One that cannot be read stops the run before `ssh` starts.
    #[test]
    fn a_secret_goes_to_stdin_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let runner = fake_ssh(dir.path(), &with_report("cat", 0));
        let by_env = run(
            &[
                "--stdin-env",
                "NICO_PW",
                "bmc-host",
                "--",
                "curl",
                "--config",
                "-",
            ],
            &runner,
            &[("NICO_PW", "hunter2-value")],
            dir.path(),
        );
        assert_eq!(by_env.out, "hunter2-value");
        assert!(!by_env.err.contains("hunter2"), "{}", by_env.err);

        std::fs::write(dir.path().join("pw"), "from-file\n").unwrap();
        let by_file = run(
            &["--stdin-file", "pw", "bmc-host", "--", "cat"],
            &runner,
            &[],
            dir.path(),
        );
        assert_eq!(by_file.out, "from-file");

        let marker = dir.path().join("ssh-ran");
        let guarded = fake_ssh(dir.path(), &format!("touch {}", marker.display()));
        let missing = run(
            &["--stdin-env", "NOT_SET", "h", "--", "true"],
            &guarded,
            &[],
            dir.path(),
        );
        assert_eq!(missing.code, ExitCode::ToolFailure);
        assert!(missing.err.contains("NOT_SET"), "{}", missing.err);
        assert!(!marker.exists(), "ssh must not start without the secret");
    }

    /// `--via` nests: the first hop is the `ssh` the tool runs, the destination is reached by
    /// an `ssh` inside it.
    #[test]
    fn hops_nest_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let runner = fake_ssh(
            dir.path(),
            &with_report(r#"for a in "$@"; do printf '%s\n' "$a"; done"#, 0),
        );
        let r = run(
            &[
                "--via",
                "cp1",
                "root@dpu1",
                "--",
                "sudo",
                "crictl",
                "ps",
                "-q",
            ],
            &runner,
            &[],
            dir.path(),
        );
        assert_eq!(r.code, ExitCode::Pass);
        let lines: Vec<&str> = r.out.lines().collect();
        let first = lines.iter().position(|l| *l == "cp1").unwrap();
        let inner = lines[first + 1];
        assert!(inner.starts_with("ssh -T -o BatchMode=yes"), "{inner}");
        assert!(inner.contains(" -- root@dpu1 "), "{inner}");
        assert!(inner.ends_with(" sh sudo crictl ps -q'"), "{inner}");
    }

    /// A writer that refuses everything, like a full disk.
    struct Refuses;

    impl Write for Refuses {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("no space left on device"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The command's bytes reach stdout and stderr as they are, text or not; and output that
    /// cannot be written is a tool failure even when the command succeeded.
    #[test]
    fn output_is_passed_on_byte_for_byte_and_a_lost_write_fails_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let runner = fake_ssh(
            dir.path(),
            &with_report(r"printf '\377\376data\000' ; printf '\375' >&2", 0),
        );
        let args = parse(&["dpu1", "--", "cat", "file.gz"]).unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(&args, &runner, &|_| None, dir.path(), &mut out, &mut err);
        assert_eq!(code, ExitCode::Pass);
        assert_eq!(out, [0xff, 0xfe, b'd', b'a', b't', b'a', 0]);
        assert!(err.contains(&0xfd), "stderr bytes pass through too");

        let mut err = Vec::new();
        let code = execute(
            &args,
            &runner,
            &|_| None,
            dir.path(),
            &mut Refuses,
            &mut err,
        );
        assert_eq!(code, ExitCode::ToolFailure);
        let said = String::from_utf8_lossy(&err);
        assert!(
            said.contains("could not write the command's output"),
            "{said}"
        );
        assert!(said.contains("no space left"), "{said}");
    }

    /// The variable that holds the secret sent on stdin is not in the environment `ssh` runs in.
    #[test]
    fn the_secret_variable_is_not_passed_on_to_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let runner = fake_ssh(
            dir.path(),
            &with_report(r#"printf '%s' "${HOME-unset}""#, 0),
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let args = parse(&["--stdin-env", "HOME", "h", "--", "true"]).unwrap();
        let lookup = |name: &str| (name == "HOME").then(|| "the-secret".to_string());
        let code = execute(&args, &runner, &lookup, dir.path(), &mut out, &mut err);
        assert_eq!(code, ExitCode::Pass);
        assert_eq!(String::from_utf8(out).unwrap(), "unset");
    }

    /// `--timeout` bounds the command and a timeout is "could not run".
    #[test]
    fn a_slow_command_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let args = parse(&["--timeout", "1", "h", "--", "true"]).unwrap();
        // The runner the command line builds, with only `ssh` itself replaced.
        let ssh = dir.path().join("ssh");
        crate::probe::write_script(&ssh, "sleep 5");
        let runner = args.runner().with_ssh_program(ssh);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let started = std::time::Instant::now();
        let code = execute(&args, &runner, &|_| None, dir.path(), &mut out, &mut err);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(code, ExitCode::ToolFailure);
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("did not finish in 1s")
        );
    }
}
