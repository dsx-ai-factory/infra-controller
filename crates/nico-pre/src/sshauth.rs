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

//! Passwords for the hosts that accept only a password, and the host keys the person is asked to
//! trust.
//!
//! The runner first connects without waiting on a person (`BatchMode`). When that fails because
//! the host wants a password, the runner asks [`Credentials`] for one and connects once more with
//! it. The password comes from, in this order: what this run already has for the host, the
//! variable [`variable_for`] names for the host, or a prompt on the terminal. Nothing is stored on
//! disk and no password is kept past the run.
//!
//! `ssh` is given the password through `SSH_ASKPASS`: the helper is this same binary, started by
//! `ssh`, and it answers only the password prompt of the host being connected to, and only once
//! (see [`askpass`]). The password is in a file only this user can read, in a private directory
//! made for that one `ssh` and removed after it; the helper deletes the file as it reads it. It is
//! not in an argument, so it is not in the process list, and not in the environment of `ssh`, so a
//! `SendEnv` in the user's configuration cannot forward it. The environment holds only the path.
//!
//! A host whose key is not in `known_hosts` fails the first connection with "Host key verification
//! failed". The runner then reads the key from the host (a connection that authenticates nothing
//! and runs nothing, into a private file), shows its fingerprint, and on a yes adds exactly that
//! key to the user's `known_hosts`, so later runs and plain `ssh` trust it too. A key that
//! *changed* is never offered: that is the case the check exists for.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::secrets::Secret;

/// The start of the name of the variable that holds the password of one host.
pub(crate) const VARIABLE_PREFIX: &str = "NICO_PRE_SSH_PASSWORD_";

/// The variable that names the file a password is in, for the helper `ssh` starts. Only the runner
/// sets it, on the one `ssh` that needs it; a nico-pre that finds it set is that helper.
pub(crate) const HELPER_FILE: &str = "NICO_PRE_ASKPASS_FILE";

/// The variable that names the login the helper may answer for, as `user@host`: the prompt of
/// another login, such as a jump host's, is not answered with this password.
pub(crate) const HELPER_FOR: &str = "NICO_PRE_ASKPASS_FOR";

/// The name of the variable that holds the password of `destination`: the prefix, then the
/// destination as it is given to `ssh`, upper-cased, with every character that is not a letter or
/// a digit replaced by `_` (a shell cannot export a name with a dot, or one that starts with a
/// digit, and the prefix keeps it from starting with one).
pub(crate) fn variable_for(destination: &str) -> String {
    let host: String = destination
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{VARIABLE_PREFIX}{host}")
}

/// Whether the message of a failed `ssh` says the host wants a password: its list of the methods
/// that can still succeed has `password` or `keyboard-interactive` in it, as in
/// `h: Permission denied (publickey,password).`
pub(crate) fn needs_password(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let Some((_, rest)) = line.split_once("Permission denied (") else {
            return false;
        };
        let Some((methods, _)) = rest.split_once(')') else {
            return false;
        };
        methods
            .split(',')
            .any(|m| matches!(m.trim(), "password" | "keyboard-interactive"))
    })
}

/// The one password method to offer a host, from the list in the message of a failed `ssh`:
/// `password` when the host lists it, else `keyboard-interactive`. `ssh` held to one method asks
/// once and sends one answer: given both, a server that rejects the password is tried again with
/// an empty keyboard-interactive answer, and an account can count that as a second failure.
pub(crate) fn password_method(stderr: &str) -> Option<&'static str> {
    let mut found = None;
    for line in stderr.lines() {
        let Some((_, rest)) = line.split_once("Permission denied (") else {
            continue;
        };
        let Some((methods, _)) = rest.split_once(')') else {
            continue;
        };
        for method in methods.split(',').map(str::trim) {
            match method {
                "password" => return Some("password"),
                "keyboard-interactive" => found = Some("keyboard-interactive"),
                _ => {}
            }
        }
    }
    found
}

/// Whether the message of a failed `ssh` says the host refused authentication and offers no
/// password method any more (`Permission denied (publickey).`): a host that wanted a password
/// before and has since changed to keys. Authentication failed, so the command never started.
pub(crate) fn password_no_longer_offered(stderr: &str) -> bool {
    stderr.contains("Permission denied (") && !needs_password(stderr)
}

/// Whether the message of a failed `ssh` says the host's key is not known (and not that it
/// changed, which is a different failure): as `BatchMode` ends the question whether to trust it,
/// or as a `StrictHostKeyChecking yes` says it.
pub(crate) fn unknown_host_key(stderr: &str) -> bool {
    stderr.contains("Host key verification failed") && !changed_host_key(stderr)
}

/// Whether the message says the key of the host is not the one on record: `ssh` warns that the
/// host identification has changed, or names the offending entry, or the key is revoked.
pub(crate) fn changed_host_key(stderr: &str) -> bool {
    stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || stderr.contains("Offending ")
        || stderr.contains("REVOKED")
}

/// The fingerprints in the output of `ssh-keygen -l -f`, as `ED25519 SHA256:...`, one for each
/// line that has a fingerprint and a key type.
pub(crate) fn fingerprints(keygen_output: &str) -> Vec<String> {
    keygen_output
        .lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let kind = words.last()?.strip_prefix('(')?.strip_suffix(')')?;
            let fingerprint = words.get(1).filter(|w| w.contains(':'))?;
            Some(format!("{kind} {fingerprint}"))
        })
        .collect()
}

/// The file `ssh` adds the keys of new hosts to, from the output of `ssh -G`: the first of
/// `userknownhostsfile`, with a leading `~/` made the home directory. `ssh -G` prints the files
/// separated by spaces and does not quote one that has a space, so a value with more than one file
/// is taken only when it is the usual pair (`known_hosts` and `known_hosts2`); `none` and any other
/// value that cannot be read with certainty is an error that says so, and nothing is written.
/// The files `ssh` reads known hosts from, from the output of `ssh -G`: the one it writes to
/// first, then `known_hosts2` when the value is the usual pair. A key in either is a key `ssh`
/// trusts, so both are looked in before one is added. The errors are those of
/// [`known_hosts_file`].
pub(crate) fn known_hosts_files(config: &str, home: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let list = config
        .lines()
        .find_map(|line| line.strip_prefix("userknownhostsfile "))
        .ok_or_else(|| "ssh does not say which known_hosts file it uses".to_string())?
        .trim();
    let words: Vec<&str> = list.split_whitespace().collect();
    let (first, second) = match words.as_slice() {
        [] => return Err("ssh names no known_hosts file".to_string()),
        ["none"] | ["\"none\""] => {
            return Err("UserKnownHostsFile is none: ssh records no host keys".to_string());
        }
        [one] => (*one, None),
        // The usual pair is the first file and the same with `2` after it. Two words that are not
        // that are one path with a space in it, which `ssh -G` does not quote.
        [first, second] if *second == format!("{first}2") && first.ends_with("known_hosts") => {
            (*first, Some(*second))
        }
        _ => {
            return Err(format!(
                "UserKnownHostsFile `{list}` has a space in a path, or more files than the usual \
                 pair: add the key with `ssh-keyscan` or connect once with ssh"
            ));
        }
    };
    let expand = |path: &str| {
        let path = path.trim_matches('"');
        match path.strip_prefix("~/") {
            Some(rest) => home
                .map(|home| home.join(rest))
                .ok_or_else(|| "there is no home directory to expand `~/` in".to_string()),
            None => Ok(PathBuf::from(path)),
        }
    };
    let mut files = vec![expand(first)?];
    if let Some(second) = second {
        files.push(expand(second)?);
    }
    Ok(files)
}

/// The `(type, key)` pairs of known_hosts lines, as `ssh-keygen -F` prints them (with its comment
/// lines, which are skipped) or as `ssh` writes them: the key type is the first word that names
/// one, and the key is the word after it.
pub(crate) fn keys_in(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            // `[@marker] hosts keytype key [comment]`: the key type is the field after the hosts,
            // not any word that looks like one (a host called `ssh-controller` is not a type).
            let first = words.next()?;
            if first.starts_with('@') {
                // A marker (`@cert-authority`, `@revoked`) comes before the hosts.
                words.next()?;
            }
            let kind = words.next()?;
            if !(kind.starts_with("ssh-") || kind.starts_with("ecdsa-") || kind.starts_with("sk-"))
            {
                return None;
            }
            Some((kind.to_string(), words.next()?.to_string()))
        })
        .collect()
}

/// The hosts a failed `ssh` names in its message: the login of a refusal
/// (`user@host: Permission denied (...)`), the host of a key it has no record of, a key that
/// changed, or one it was asked to trust. Lower-cased, without brackets and port.
pub(crate) fn named_hosts(stderr: &str) -> Vec<String> {
    let clean = |host: &str| {
        let host = host.trim().trim_matches(['\'', '"', ',']);
        // `[host]:port` is the host inside the brackets; an IPv6 address is kept whole, its colons
        // are not punctuation.
        if let Some(inside) = host.strip_prefix('[') {
            return inside.split(']').next().unwrap_or("").to_ascii_lowercase();
        }
        if host.parse::<std::net::Ipv6Addr>().is_ok() {
            return host.to_ascii_lowercase();
        }
        host.trim_end_matches(['.', ':', ',']).to_ascii_lowercase()
    };
    let mut hosts = Vec::new();
    for line in stderr.lines() {
        if let Some((login, _)) = line.split_once(": Permission denied (") {
            // `ssh` names the login, `user@host`; a refusal without one names no host.
            if let Some((_, host)) = login.rsplit_once('@') {
                hosts.push(clean(host));
            }
        } else if let Some((_, rest)) = line.split_once("host key is known for ") {
            hosts.push(clean(rest.split_whitespace().next().unwrap_or("")));
        } else if let Some((_, rest)) = line.split_once("Host key for ") {
            hosts.push(clean(rest.split_whitespace().next().unwrap_or("")));
        } else if let Some((_, rest)) = line.split_once("authenticity of host '") {
            hosts.push(clean(rest.split_whitespace().next().unwrap_or("")));
        }
    }
    hosts.retain(|host| !host.is_empty());
    hosts
}

/// Whether a failure can be the first hop's: it names no host, or names one of `first_hop`. A
/// refusal or a host key the inner hop of a nested `ssh` reports names that hop, and the first
/// hop's password or key is not the answer to it.
pub(crate) fn attributable(stderr: &str, first_hop: &[String]) -> bool {
    let named = named_hosts(stderr);
    named.is_empty()
        || named
            .iter()
            .any(|host| first_hop.iter().any(|h| h.eq_ignore_ascii_case(host)))
}

/// Holds the advisory lock beside a known_hosts file, so that two `nico-pre` runs that were each
/// asked about the same host do not both look and then both write: the second looks again, after
/// the first has written. `ssh` itself does not take this lock.
pub(crate) struct KnownHostsLock {
    _file: std::fs::File,
}

/// How long to wait for another `nico-pre` that holds the lock.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Takes the lock for `path` (a lock file with `.nico-pre.lock` added, in the same directory,
/// private when made), waiting up to [`LOCK_WAIT`] for another holder. It is released when the
/// returned value is dropped.
pub(crate) fn lock_known_hosts(path: &Path) -> std::io::Result<KnownHostsLock> {
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(dir)?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".nico-pre.lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(PathBuf::from(name))?;
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(KnownHostsLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "another nico-pre holds the lock on it",
                ));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Adds `lines` (known_hosts lines) to `path`, creating it, and its directory, private when it
/// does not exist, and starting on a new line when the file does not end on one.
pub(crate) fn append_known_hosts(path: &Path, lines: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(dir)?;
    }
    let existing = std::fs::read(path).unwrap_or_default();
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    let mut text = String::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        text.push('\n');
    }
    text.push_str(lines.trim_end());
    text.push('\n');
    file.write_all(text.as_bytes())
}

/// A directory only this user can enter, removed when it is dropped.
pub(crate) struct PrivateDir(PathBuf);

impl PrivateDir {
    pub(crate) fn new() -> std::io::Result<Self> {
        Self::with_purpose("hostkey")
    }

    /// A private directory whose name says what it is for.
    pub(crate) fn with_purpose(purpose: &str) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::DirBuilderExt as _;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let path =
            std::env::temp_dir().join(format!("nico-pre-{purpose}-{}-{nanos}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// Whether `prompt` is the password prompt of the login `expected` (`user@host`), when that is
/// known, matched whole: `ssh` asks `user@host's password:` for a password, and
/// `(user@host) Password:` for a keyboard-interactive one. A key's passphrase, a password to change, a verification code or a
/// host key to accept is not, and the prompt of another login, a jump host's, is not the one
/// the password is for. A prompt that only has `password` in it, such as the path of a key, is
/// not a password prompt.
pub(crate) fn is_password_prompt(prompt: &str, expected: Option<&str>) -> bool {
    let lower = prompt.trim().to_ascii_lowercase();
    if !lower.ends_with("password:") {
        return false;
    }
    if [
        "passphrase",
        "new password",
        "current password",
        "old password",
        "retype",
    ]
    .iter()
    .any(|other| lower.contains(other))
    {
        return false;
    }
    // `ssh` names the login whole: `user@host's password:` or `(user@host) Password:`. A prompt
    // that merely contains it, such as a jump host's login that ends in the same text, is not it.
    expected.is_none_or(|login| {
        let login = login.to_ascii_lowercase();
        lower == format!("{login}'s password:") || lower == format!("({login}) password:")
    })
}

/// The password in `file`, which is deleted as it is read: the helper answers once, so a host that
/// offers `password` and `keyboard-interactive` gets one submission, not two, and a second prompt
/// is answered with nothing.
fn take_password(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    std::fs::remove_file(file).ok()?;
    Some(text.trim_end_matches(['\r', '\n']).to_string())
}

/// Writes `password` to a new file only this user can read, in `dir`, for the helper to take.
pub(crate) fn write_password_file(dir: &PrivateDir, password: &str) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;

    let path = dir.path().join("password");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&path)?;
    file.write_all(password.as_bytes())?;
    Ok(path)
}

/// The helper `ssh` starts: prints the password to the password prompt of the login it is for,
/// once, and fails when it has none to give.
pub(crate) fn askpass(
    prompt: Option<&OsStr>,
    file: &OsStr,
    login: Option<&OsStr>,
) -> std::process::ExitCode {
    use std::io::Write as _;

    let prompt = prompt.map(|p| p.to_string_lossy().into_owned());
    let login = login.map(|l| l.to_string_lossy().into_owned());
    if !is_password_prompt(prompt.as_deref().unwrap_or(""), login.as_deref()) {
        return std::process::ExitCode::FAILURE;
    }
    let Some(password) = take_password(Path::new(file)) else {
        return std::process::ExitCode::FAILURE;
    };
    match writeln!(std::io::stdout(), "{password}") {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => std::process::ExitCode::FAILURE,
    }
}

/// The names, among `names`, of the variables the runner keeps from every program it starts: the
/// passwords the operator set for hosts, and the helper's. The one `ssh` that needs a password is
/// given the helper's afterwards.
pub(crate) fn withheld(names: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    names
        .into_iter()
        .filter(|name| {
            let name = name.to_string_lossy();
            name.starts_with(VARIABLE_PREFIX) || name == HELPER_FILE || name == HELPER_FOR
        })
        .collect()
}

/// Where a password comes from, apart from what the run already has.
pub(crate) trait Source: Send + Sync {
    /// The value of the environment variable `name`, when it is set and not empty.
    fn variable(&self, name: &str) -> Option<String>;
    /// What the person typed at `question`, with what they typed hidden; `None` when there is no
    /// terminal to ask on. An empty answer is the person taking the offer in `question`.
    fn ask(&self, question: &str) -> Option<String>;
    /// What the person typed at `question`, shown as they type it; `None` when there is no
    /// terminal to ask on.
    fn confirm(&self, question: &str) -> Option<String>;
    /// Tells the person something that does not stop the run.
    fn warn(&self, message: &str);
}

/// The environment and the terminal of this process.
#[cfg_attr(test, allow(dead_code, reason = "tests script the source"))]
struct Terminal;

impl Source for Terminal {
    fn variable(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    }

    fn ask(&self, question: &str) -> Option<String> {
        read_tty(question, true)
    }

    fn confirm(&self, question: &str) -> Option<String> {
        read_tty(question, false)
    }

    fn warn(&self, message: &str) {
        eprintln!("{message}");
    }
}

/// Asks on the controlling terminal, not on stdin or stdout, which a run may have redirected (the
/// JSON report is on stdout). With `hidden`, the echo is turned off with `stty` for the answer and
/// restored after; where it cannot be turned off, nothing is asked.
#[cfg(unix)]
#[cfg_attr(test, allow(dead_code, reason = "tests script the source"))]
fn read_tty(question: &str, hidden: bool) -> Option<String> {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::{Command, Stdio};

    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let mut out = tty.try_clone().ok()?;
    if hidden {
        // The echo is turned off and restored by a shell of its own that traps the signals: a
        // Ctrl-C at the prompt ends this process, and the shell still puts the terminal back as
        // it was before the shell the operator comes back to sees it.
        write!(out, "{question}").ok()?;
        out.flush().ok()?;
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(HIDDEN_READ)
            .stdin(Stdio::from(tty.try_clone().ok()?))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // The passwords the operator set for hosts are for this tool, not for what it starts.
        for name in withheld(std::env::vars_os().map(|(name, _)| name)) {
            command.env_remove(name);
        }
        let output = command.output();
        writeln!(out).ok();
        let output = output.ok().filter(|o| o.status.success())?;
        let line = String::from_utf8_lossy(&output.stdout).into_owned();
        return Some(line.trim_end_matches(['\r', '\n']).to_string());
    }
    let mut line = String::new();
    let read = write!(out, "{question}")
        .and_then(|()| out.flush())
        .and_then(|()| BufReader::new(&tty).read_line(&mut line));
    read.ok()?;
    Some(line.trim_end_matches(['\r', '\n']).to_string())
}

/// The program that reads one line with the terminal's echo off: it restores the terminal's
/// settings when it ends, however it ends (the line, end of input, an interrupt or a hang-up).
#[cfg(unix)]
const HIDDEN_READ: &str = "saved=$(stty -g) || exit 1\n\
    trap 'stty \"$saved\"' EXIT INT TERM HUP\n\
    stty -echo || exit 1\n\
    IFS= read -r line\n\
    printf '%s' \"$line\"\n";

#[cfg(not(unix))]
#[cfg_attr(test, allow(dead_code, reason = "tests script the source"))]
fn read_tty(_question: &str, _hidden: bool) -> Option<String> {
    None
}

/// The passwords this run has and where it gets the next one, and what the person has said about
/// the host keys they were asked to trust.
pub(crate) struct Credentials {
    source: Arc<dyn Source>,
    state: Mutex<State>,
    keys: Mutex<KeyState>,
}

/// What the person said about host keys.
#[derive(Default)]
struct KeyState {
    /// The hosts whose key they refused: not asked again in this run.
    declined: HashSet<String>,
    /// They answered "all": every host left is trusted without asking.
    all: bool,
}

/// What became of the question whether to trust a host key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyDecision {
    Trusted,
    Declined,
    /// Nobody could be asked: no terminal.
    Nobody,
}

#[derive(Default)]
struct State {
    /// The password that worked, or is being tried, for a destination.
    by_destination: HashMap<String, Arc<Secret>>,
    /// The password typed for a user, and the destination it was typed for, to offer for the
    /// next host that user logs in to.
    by_user: HashMap<String, (String, Arc<Secret>)>,
    /// How many times a destination refused a password in this run.
    refusals: HashMap<String, u8>,
    /// The one password method a destination offered, once its refusal said which.
    methods: HashMap<String, &'static str>,
    /// The destinations whose password was taken from their variable: a value that was refused is
    /// not replaced by typing, so such a destination is not asked again.
    from_variable: HashSet<String>,
    /// The destination each password variable was first used for: two destinations whose names
    /// give the same variable (`rack-a.site1` and `rack.a-site1`) must not share one password.
    variable_owner: HashMap<String, String>,
}

/// The passwords one run tries for one destination: the second is for a typing mistake, and an
/// account may lock after a few failures, so there is no third.
pub(crate) const PASSWORD_ATTEMPTS: u8 = 2;

impl Default for Credentials {
    fn default() -> Self {
        // A test that meets a host that wants a password must not stop to ask the developer.
        #[cfg(test)]
        return Self::new(Arc::new(Unattended));
        #[cfg(not(test))]
        Self::new(Arc::new(Terminal))
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials(<redacted>)")
    }
}

impl Credentials {
    pub(crate) fn new(source: Arc<dyn Source>) -> Self {
        Self {
            source,
            state: Mutex::default(),
            keys: Mutex::default(),
        }
    }

    /// Whether the person already refused the key of `destination` in this run.
    pub(crate) fn key_declined(&self, destination: &str) -> bool {
        self.lock_keys().declined.contains(destination)
    }

    /// Whether to trust the key of `destination`: `auto` (the operator said to trust new keys) or
    /// an earlier "all" say yes; otherwise the person is asked `question`, and a yes, an "a" for
    /// all, or anything else (a no) is the answer. One question at a time.
    pub(crate) fn decide_key(&self, destination: &str, question: &str, auto: bool) -> KeyDecision {
        let mut keys = self.lock_keys();
        if auto || keys.all {
            return KeyDecision::Trusted;
        }
        if keys.declined.contains(destination) {
            return KeyDecision::Declined;
        }
        let Some(answer) = self.source.confirm(question) else {
            return KeyDecision::Nobody;
        };
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => KeyDecision::Trusted,
            "a" | "all" => {
                keys.all = true;
                KeyDecision::Trusted
            }
            _ => {
                keys.declined.insert(destination.to_string());
                KeyDecision::Declined
            }
        }
    }

    fn lock_keys(&self) -> std::sync::MutexGuard<'_, KeyState> {
        self.keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The password this run already has for `destination`.
    pub(crate) fn cached(&self, destination: &str) -> Option<Arc<Secret>> {
        self.lock().by_destination.get(destination).cloned()
    }

    /// Forgets the password and the method of `destination` without counting a refusal: the host
    /// no longer offers a password, so what it was given is not wrong, only not wanted.
    pub(crate) fn unlearn(&self, destination: &str) {
        let mut state = self.lock();
        state.methods.remove(destination);
        if let Some(secret) = state.by_destination.remove(destination) {
            state
                .by_user
                .retain(|_, (_, offered)| !Arc::ptr_eq(offered, &secret));
        }
    }

    /// Records the password method `destination` offered.
    pub(crate) fn note_method(&self, destination: &str, method: &'static str) {
        self.lock().methods.insert(destination.to_string(), method);
    }

    /// The password method `destination` offered, when a refusal of it said which.
    pub(crate) fn method(&self, destination: &str) -> Option<&'static str> {
        self.lock().methods.get(destination).copied()
    }

    /// Whether `destination` has used up what a run tries for it: a variable's value that it
    /// refused (typing a different one is not possible), or [`PASSWORD_ATTEMPTS`] refusals of what
    /// was typed. It is not asked for a password again.
    pub(crate) fn exhausted(&self, destination: &str) -> bool {
        let state = self.lock();
        let refusals = state.refusals.get(destination).copied().unwrap_or(0);
        // The limit of one is for a value this destination took from its variable, not for any
        // destination whose name gives a variable that is set (the other host of a collision
        // types its own password and may correct a typing mistake).
        refusals >= PASSWORD_ATTEMPTS || (refusals > 0 && state.from_variable.contains(destination))
    }

    /// A password for `destination`: the one in its variable, else what the person types, which
    /// may be the offer to use the one typed for another host of the same user. `user` is asked
    /// for only when there is something to offer. The prompts are one at a time. A destination
    /// that has [`exhausted`](Self::exhausted) what a run tries gets none.
    pub(crate) fn obtain(
        &self,
        destination: &str,
        user: impl FnOnce() -> Option<String>,
    ) -> Option<Arc<Secret>> {
        if self.exhausted(destination) {
            return None;
        }
        let mut state = self.lock();
        let refused = state.refusals.get(destination).copied().unwrap_or(0) > 0;
        let variable = variable_for(destination);
        let owner = state
            .variable_owner
            .entry(variable.clone())
            .or_insert_with(|| destination.to_string())
            .clone();
        if owner != destination && self.source.variable(&variable).is_some() {
            // The same name for another host: its password is not assumed to be this one's.
            self.source.warn(&format!(
                "nico-pre: {variable} is the variable of both {owner} and {destination}; it is \
                 used for {owner} only. Give {destination} a name that differs in more than \
                 punctuation, or enter its password when asked"
            ));
        } else if let Some(value) = self.source.variable(&variable) {
            let secret = Arc::new(Secret::new(value));
            state
                .by_destination
                .insert(destination.to_string(), Arc::clone(&secret));
            state.from_variable.insert(destination.to_string());
            return Some(secret);
        }
        let user = user();
        let offer = user
            .as_deref()
            .and_then(|user| state.by_user.get(user).cloned());
        let question = match &offer {
            Some((typed_for, _)) => {
                format!("Password for {destination} (Enter = the one typed for {typed_for}): ")
            }
            None if refused => {
                format!("Password for {destination} (the last one was not accepted): ")
            }
            None => format!("Password for {destination}: "),
        };
        let typed = self.source.ask(&question)?;
        let secret = if typed.is_empty() {
            offer?.1
        } else {
            Arc::new(Secret::new(typed))
        };
        state
            .by_destination
            .insert(destination.to_string(), Arc::clone(&secret));
        if let Some(user) = user {
            state
                .by_user
                .entry(user)
                .or_insert_with(|| (destination.to_string(), Arc::clone(&secret)));
        }
        Some(secret)
    }

    /// Drops the password of `destination`: the host did not accept it, so it is neither used
    /// again nor offered for another host. The refusal is counted.
    pub(crate) fn forget(&self, destination: &str) {
        let mut state = self.lock();
        *state.refusals.entry(destination.to_string()).or_insert(0) += 1;
        if let Some(secret) = state.by_destination.remove(destination) {
            state
                .by_user
                .retain(|_, (_, offered)| !Arc::ptr_eq(offered, &secret));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while a password was being typed leaves nothing half-written worth refusing.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A source that has nothing: no variable and no terminal.
#[cfg(test)]
struct Unattended;

#[cfg(test)]
impl Source for Unattended {
    fn variable(&self, _name: &str) -> Option<String> {
        None
    }

    fn ask(&self, _question: &str) -> Option<String> {
        None
    }

    fn confirm(&self, _question: &str) -> Option<String> {
        None
    }

    fn warn(&self, _message: &str) {}
}

/// A source a test scripts: some variables, the answers to the password prompts in order, and the
/// answers to the questions whether to trust a key. It records each question.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Scripted {
    variables: HashMap<String, String>,
    answers: Mutex<std::collections::VecDeque<String>>,
    asked: Mutex<Vec<String>>,
    decisions: Mutex<std::collections::VecDeque<String>>,
    confirmed: Mutex<Vec<String>>,
    warned: Mutex<Vec<String>>,
}

#[cfg(test)]
impl Scripted {
    pub(crate) fn new(variables: &[(&str, &str)], answers: &[&str]) -> Arc<Self> {
        Self::with_decisions(variables, answers, &[])
    }

    pub(crate) fn with_decisions(
        variables: &[(&str, &str)],
        answers: &[&str],
        decisions: &[&str],
    ) -> Arc<Self> {
        Arc::new(Self {
            variables: variables
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            answers: Mutex::new(answers.iter().map(|a| (*a).to_string()).collect()),
            asked: Mutex::default(),
            decisions: Mutex::new(decisions.iter().map(|a| (*a).to_string()).collect()),
            confirmed: Mutex::default(),
            warned: Mutex::default(),
        })
    }

    /// The password questions put to the person, in order.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    /// The host key questions put to the person, in order.
    pub(crate) fn confirmed(&self) -> Vec<String> {
        self.confirmed.lock().unwrap().clone()
    }

    /// What the person was told, in order.
    pub(crate) fn warned(&self) -> Vec<String> {
        self.warned.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl Source for Scripted {
    fn variable(&self, name: &str) -> Option<String> {
        self.variables.get(name).cloned()
    }

    fn ask(&self, question: &str) -> Option<String> {
        self.asked.lock().unwrap().push(question.to_string());
        self.answers.lock().unwrap().pop_front()
    }

    fn confirm(&self, question: &str) -> Option<String> {
        self.confirmed.lock().unwrap().push(question.to_string());
        self.decisions.lock().unwrap().pop_front()
    }

    fn warn(&self, message: &str) {
        self.warned.lock().unwrap().push(message.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The variable of a host: the host as `ssh` gets it, upper-cased, anything that is not a
    /// letter or digit a `_`, behind the prefix.
    #[test]
    fn a_host_has_one_variable_a_shell_can_export() {
        let cases = [
            ("control22", "NICO_PRE_SSH_PASSWORD_CONTROL22"),
            ("7.243.86.129", "NICO_PRE_SSH_PASSWORD_7_243_86_129"),
            (
                "bmc-a.site1.example",
                "NICO_PRE_SSH_PASSWORD_BMC_A_SITE1_EXAMPLE",
            ),
            (
                "nicouser@7.243.86.129",
                "NICO_PRE_SSH_PASSWORD_NICOUSER_7_243_86_129",
            ),
            ("é1", "NICO_PRE_SSH_PASSWORD__1"),
        ];
        for (host, variable) in cases {
            assert_eq!(variable_for(host), variable, "{host}");
            assert!(
                variable
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
                "{variable}"
            );
        }
    }

    /// Only the message that lists `password` or `keyboard-interactive` among the methods left
    /// is a host that wants a password; a host key, a refused connection, or a key-only host is
    /// not.
    #[test]
    fn only_a_host_that_lists_a_password_method_wants_one() {
        let cases = [
            ("h: Permission denied (publickey,password).", true),
            ("u@h: Permission denied (password).", true),
            (
                "h: Permission denied (publickey,keyboard-interactive).",
                true,
            ),
            (
                "h: Permission denied (publickey,gssapi-keyex,gssapi-with-mic,password).",
                true,
            ),
            (
                "warning\nh: Permission denied (publickey,password).\n",
                true,
            ),
            ("h: Permission denied (publickey).", false),
            ("Permission denied, please try again.", false),
            ("Host key verification failed.", false),
            ("ssh: connect to host h port 22: Connection refused", false),
            (
                "h: Permission denied (publickey,passwordless-thing).",
                false,
            ),
            ("", false),
        ];
        for (stderr, wants) in cases {
            assert_eq!(needs_password(stderr), wants, "{stderr:?}");
        }
    }

    /// The helper gives the password to a prompt that asks for one and to nothing else: not a
    /// passphrase, a host key, or a code.
    #[test]
    fn the_helper_answers_only_a_password_prompt() {
        let cases = [
            ("nicouser@control22's password: ", true),
            ("Password: ", true),
            ("(nicouser@control22) Password: ", true),
            (
                "Enter passphrase for key '/home/u/.ssh/id_ed25519': ",
                false,
            ),
            (
                "The authenticity of host 'h' can't be established.\nAre you sure you want to continue connecting (yes/no)? ",
                false,
            ),
            ("Verification code: ", false),
            ("", false),
        ];
        for (prompt, answered) in cases {
            assert_eq!(is_password_prompt(prompt, None), answered, "{prompt:?}");
        }
        // With the login known, only its own password prompt is answered: a jump host's is not,
        // and nor is a prompt that only mentions `password` in a path.
        for (prompt, login, answered) in [
            (
                "nicouser@7.243.86.129's password: ",
                "nicouser@7.243.86.129",
                true,
            ),
            (
                "(nicouser@7.243.86.129) Password: ",
                "nicouser@7.243.86.129",
                true,
            ),
            ("jump@10.0.0.1's password: ", "nicouser@7.243.86.129", false),
            (
                "xnicouser@7.243.86.129's password: ",
                "nicouser@7.243.86.129",
                false,
            ),
            (
                "Enter passphrase for key '/home/u/.ssh/password-backup': ",
                "nicouser@7.243.86.129",
                false,
            ),
            ("Enter passphrase for key '/home/u/password:'", "u@h", false),
            ("New password: ", "u@h", false),
            ("Current password: ", "u@h", false),
        ] {
            assert_eq!(
                is_password_prompt(prompt, Some(login)),
                answered,
                "{prompt:?} for {login}"
            );
        }
    }

    /// The variables kept from every child: a host's password and the helper's value, nothing
    /// else, the user's own `SSH_ASKPASS` included.
    #[test]
    fn the_runner_withholds_the_password_variables_and_no_others() {
        let names = [
            "PATH",
            "SSH_ASKPASS",
            "SSH_ASKPASS_REQUIRE",
            "NICO_PRE_SSH_PASSWORD_CONTROL22",
            "NICO_PRE_SSH_PASSWORD_7_243_86_129",
            "NICO_PRE_ASKPASS_FILE",
            "NICO_PRE_ASKPASS_FOR",
            "NICO_PRE_NTP_PORT",
        ]
        .map(OsString::from);
        let kept = withheld(names);
        assert_eq!(
            kept,
            [
                "NICO_PRE_SSH_PASSWORD_CONTROL22",
                "NICO_PRE_SSH_PASSWORD_7_243_86_129",
                "NICO_PRE_ASKPASS_FILE",
                "NICO_PRE_ASKPASS_FOR"
            ]
            .map(OsString::from)
        );
    }

    /// A password typed for one host of a user is offered for the next host of that user, and
    /// the empty answer takes the offer; another user gets no offer, and a password a host
    /// refused is neither used again for it nor offered to another.
    #[test]
    fn a_typed_password_is_offered_to_the_next_host_of_the_same_user() {
        let source = Scripted::new(&[], &["pw-one", "", "pw-other", ""]);
        let credentials = Credentials::new(source.clone());
        let user = |name: &'static str| move || Some(name.to_string());

        let first = credentials.obtain("a@h1", user("a")).unwrap();
        assert_eq!(first.expose(), "pw-one");
        let second = credentials.obtain("a@h2", user("a")).unwrap();
        assert_eq!(
            second.expose(),
            "pw-one",
            "the empty answer takes the offer"
        );
        let other = credentials.obtain("b@h3", user("b")).unwrap();
        assert_eq!(other.expose(), "pw-other");

        let asked = source.asked();
        assert_eq!(asked[0], "Password for a@h1: ");
        assert_eq!(
            asked[1],
            "Password for a@h2 (Enter = the one typed for a@h1): "
        );
        assert_eq!(asked[2], "Password for b@h3: ", "no offer across users");

        // Refused: not kept, not offered; and an empty answer with nothing to take is no
        // password.
        credentials.forget("a@h1");
        assert!(credentials.cached("a@h1").is_none());
        assert!(
            credentials.cached("a@h2").is_some(),
            "a host that took the password keeps it"
        );
        assert!(credentials.obtain("a@h4", user("a")).is_none());
        assert_eq!(source.asked().last().unwrap(), "Password for a@h4: ");
    }

    /// The variable beats the prompt, which is then not asked.
    #[test]
    fn the_variable_is_used_before_the_prompt() {
        let source = Scripted::new(
            &[("NICO_PRE_SSH_PASSWORD_CONTROL22", "from-env")],
            &["typed"],
        );
        let credentials = Credentials::new(source.clone());
        let got = credentials.obtain("control22", || None).unwrap();
        assert_eq!(got.expose(), "from-env");
        assert!(source.asked().is_empty());
        assert_eq!(
            credentials.cached("control22").unwrap().expose(),
            "from-env"
        );
    }

    /// A host key that is not known is told from one that changed: only the first is offered for
    /// trust. The messages are the ones `ssh` writes under `BatchMode` and under
    /// `StrictHostKeyChecking yes`.
    #[test]
    fn an_unknown_host_key_is_told_from_a_changed_one() {
        let changed = "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                       @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                       Offending ED25519 key in /home/u/.ssh/known_hosts:3\n\
                       Host key verification failed.";
        let cases = [
            ("Host key verification failed.", true, false),
            (
                "No ED25519 host key is known for h and you have requested strict checking.\n\
                 Host key verification failed.",
                true,
                false,
            ),
            (changed, false, true),
            (
                "Offending ECDSA key in /home/u/.ssh/known_hosts:7\nHost key verification failed.",
                false,
                true,
            ),
            (
                "@ REVOKED host key\nHost key verification failed.",
                false,
                true,
            ),
            ("h: Permission denied (publickey,password).", false, false),
            (
                "ssh: connect to host h port 22: Connection refused",
                false,
                false,
            ),
            ("", false, false),
        ];
        for (stderr, unknown, changed) in cases {
            assert_eq!(unknown_host_key(stderr), unknown, "{stderr:?}");
            assert_eq!(changed_host_key(stderr), changed, "{stderr:?}");
        }
    }

    /// The fingerprints come out as the key type and the fingerprint, whatever the comment.
    #[test]
    fn fingerprints_are_read_from_the_output_of_ssh_keygen() {
        let printed = "256 SHA256:AbC+dEf/123 control22 (ED25519)\n\
                       3072 SHA256:xyz789 [10.0.0.1]:2222 (RSA)\n\
                       \n\
                       not a fingerprint line\n";
        assert_eq!(
            fingerprints(printed),
            ["ED25519 SHA256:AbC+dEf/123", "RSA SHA256:xyz789"]
        );
        assert!(fingerprints("").is_empty());
        assert!(fingerprints("no such file").is_empty());
    }

    /// The file new keys go to is the first of `userknownhostsfile`, with `~/` made the home;
    /// a value that cannot be read with certainty, or `none`, is an error and nothing is written.
    fn known_hosts_file(config: &str, home: Option<&Path>) -> Result<PathBuf, String> {
        known_hosts_files(config, home).map(|mut files| files.remove(0))
    }

    #[test]
    fn the_known_hosts_file_is_the_first_one_ssh_would_write() {
        let home = Path::new("/home/u");
        let cases = [
            (
                "user u\nuserknownhostsfile ~/.ssh/known_hosts ~/.ssh/known_hosts2\n",
                Some("/home/u/.ssh/known_hosts"),
            ),
            (
                "userknownhostsfile /home/u/.ssh/known_hosts /home/u/.ssh/known_hosts2\n",
                Some("/home/u/.ssh/known_hosts"),
            ),
            (
                "userknownhostsfile /etc/site_hosts\n",
                Some("/etc/site_hosts"),
            ),
            ("userknownhostsfile \"/path/hosts\"\n", Some("/path/hosts")),
            ("user u\n", None),
            ("", None),
            // `ssh -G` does not quote a path with a space: it cannot be told from two files.
            (
                "userknownhostsfile /home/operator/site keys/known_hosts\n",
                None,
            ),
            ("userknownhostsfile /a /b /c\n", None),
            ("userknownhostsfile none\n", None),
        ];
        for (config, file) in cases {
            assert_eq!(
                known_hosts_file(config, Some(home)).ok(),
                file.map(PathBuf::from),
                "{config:?}"
            );
        }
        let none = known_hosts_file("userknownhostsfile none", Some(home)).unwrap_err();
        assert!(none.contains("records no host keys"), "{none}");
        let spaced = known_hosts_file(
            "userknownhostsfile /home/operator/site keys/known_hosts",
            Some(home),
        )
        .unwrap_err();
        assert!(spaced.contains("has a space in a path"), "{spaced}");
        // One path with a space that ends in `known_hosts2` is not the usual pair.
        let ambiguous =
            known_hosts_file("userknownhostsfile /tmp/site keys-known_hosts2", Some(home))
                .unwrap_err();
        assert!(ambiguous.contains("has a space in a path"), "{ambiguous}");
        // The usual pair is the file and the same with `2`; both are looked in.
        assert_eq!(
            known_hosts_files(
                "userknownhostsfile ~/.ssh/known_hosts ~/.ssh/known_hosts2",
                Some(home)
            )
            .unwrap(),
            [
                home.join(".ssh/known_hosts"),
                home.join(".ssh/known_hosts2")
            ]
        );
        assert!(known_hosts_file("userknownhostsfile ~/.ssh/known_hosts", None).is_err());
    }

    #[test]
    fn a_key_is_added_on_its_own_line_and_the_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub/.ssh/known_hosts");
        append_known_hosts(&file, "a ssh-ed25519 AAAA1\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "a ssh-ed25519 AAAA1\n"
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);

        append_known_hosts(&file, "b ssh-ed25519 AAAA2").unwrap();
        std::fs::write(&file, "old ssh-rsa AAAA0").unwrap(); // no newline at the end
        append_known_hosts(&file, "c ssh-ed25519 AAAA3\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "old ssh-rsa AAAA0\nc ssh-ed25519 AAAA3\n"
        );
    }

    /// The private directory is the user's alone and is gone when dropped.
    #[test]
    fn the_private_directory_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = PrivateDir::new().unwrap();
        let path = dir.path().to_path_buf();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::write(path.join("known_hosts"), "x").unwrap();
        drop(dir);
        assert!(!path.exists());
    }

    /// The answer to "trust this key?": a yes trusts it, "a" trusts it and every host after it
    /// without asking again, anything else refuses it for the rest of the run, the operator's
    /// flag trusts without asking, and with nobody to ask nothing is trusted.
    #[test]
    fn a_host_key_is_trusted_on_a_yes_and_asked_about_once() {
        let ask = |answers: &[&str]| {
            let source = Scripted::with_decisions(&[], &[], answers);
            (Credentials::new(source.clone()), source)
        };

        let (credentials, source) = ask(&["y", "N", "anything"]);
        assert_eq!(
            credentials.decide_key("h1", "q1", false),
            KeyDecision::Trusted
        );
        assert_eq!(
            credentials.decide_key("h2", "q2", false),
            KeyDecision::Declined
        );
        assert!(credentials.key_declined("h2") && !credentials.key_declined("h1"));
        assert_eq!(
            credentials.decide_key("h2", "q2 again", false),
            KeyDecision::Declined,
            "not asked again"
        );
        assert_eq!(
            credentials.decide_key("h3", "q3", false),
            KeyDecision::Declined
        );
        assert_eq!(source.confirmed(), ["q1", "q2", "q3"]);

        let (credentials, source) = ask(&["a"]);
        assert_eq!(
            credentials.decide_key("h1", "q1", false),
            KeyDecision::Trusted
        );
        assert_eq!(
            credentials.decide_key("h2", "q2", false),
            KeyDecision::Trusted
        );
        assert_eq!(source.confirmed().len(), 1, "all means no more questions");

        let (credentials, source) = ask(&[]);
        assert_eq!(
            credentials.decide_key("h1", "q1", true),
            KeyDecision::Trusted
        );
        assert!(source.confirmed().is_empty(), "the flag asks nobody");
        assert_eq!(
            credentials.decide_key("h1", "q1", false),
            KeyDecision::Nobody
        );
        assert_eq!(source.confirmed().len(), 1);
    }

    /// No password is shown by a debug print.
    #[test]
    fn credentials_do_not_print() {
        let credentials = Credentials::new(Scripted::new(&[], &["s3cret-pw"]));
        credentials.obtain("h", || None).unwrap();
        assert!(!format!("{credentials:?}").contains("s3cret"));
    }

    /// The helper takes the password from its file once and deletes it: a second prompt of the same
    /// `ssh` (a host that offers `password` and `keyboard-interactive`) gets nothing, so one
    /// attempt is one submission.
    #[test]
    fn the_password_is_given_once_and_the_file_is_gone() {
        let dir = PrivateDir::with_purpose("askpass-test").unwrap();
        let file = write_password_file(&dir, "hunter2").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{mode:o}");
        }
        assert_eq!(take_password(&file), Some("hunter2".to_string()));
        assert!(!file.exists());
        assert_eq!(take_password(&file), None);
        // A second file in the same directory is refused: nothing is written over a password.
        write_password_file(&dir, "a").unwrap();
        assert!(write_password_file(&dir, "b").is_err());
    }

    /// Two destinations whose names make one variable do not share the password in it: the first
    /// has it, the second is told and asked.
    #[test]
    fn two_hosts_with_one_variable_name_do_not_share_a_password() {
        let variable = variable_for("rack-a.site1");
        assert_eq!(variable, variable_for("rack.a-site1"));
        let source = Scripted::new(&[(variable.as_str(), "shared")], &["typed"]);
        let credentials = Credentials::new(source.clone());
        let first = credentials.obtain("rack-a.site1", || None).unwrap();
        assert_eq!(first.expose(), "shared");
        let second = credentials.obtain("rack.a-site1", || None).unwrap();
        assert_eq!(second.expose(), "typed");
        assert_eq!(source.asked().len(), 1);
        let warned = source.warned();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].contains("is the variable of both rack-a.site1 and rack.a-site1"),
            "{warned:?}"
        );
        // The same host asking again keeps its password.
        let again = Credentials::new(Scripted::new(&[(variable.as_str(), "shared")], &[]));
        assert!(again.obtain("rack-a.site1", || None).is_some());
        assert!(again.obtain("rack-a.site1", || None).is_some());
    }

    /// The hosts a failed `ssh` names, and whether a failure can be the first hop's.
    #[test]
    fn a_failure_is_the_first_hops_unless_it_names_another_host() {
        let first: Vec<String> = ["cp1", "7.243.86.129"].map(String::from).to_vec();
        for (stderr, hosts, attributable_to_first) in [
            (
                "nicouser@7.243.86.129: Permission denied (publickey,password).",
                vec!["7.243.86.129"],
                true,
            ),
            (
                "ubuntu@dpu1: Permission denied (publickey,password).",
                vec!["dpu1"],
                false,
            ),
            // A refusal that names no login names no host.
            ("h: Permission denied (publickey).", vec![], true),
            ("Host key verification failed.", vec![], true),
            (
                "No ED25519 host key is known for dpu1 and you have requested strict checking.\nHost key verification failed.",
                vec!["dpu1"],
                false,
            ),
            (
                "No ED25519 host key is known for [cp1]:2222 and you have requested strict checking.",
                vec!["cp1"],
                true,
            ),
            (
                "Host key for 7.243.86.129 has changed and you have requested strict checking.",
                vec!["7.243.86.129"],
                true,
            ),
            // An IPv6 address keeps its colons; the bracket form keeps only the host.
            ("u@::1: Permission denied (password).", vec!["::1"], false),
            (
                "u@fe80::1: Permission denied (password).",
                vec!["fe80::1"],
                false,
            ),
            (
                "u@[2001:db8::7]:2222: Permission denied (password).",
                vec!["2001:db8::7"],
                false,
            ),
        ] {
            assert_eq!(named_hosts(stderr), hosts, "{stderr}");
            assert_eq!(
                attributable(stderr, &first),
                attributable_to_first,
                "{stderr}"
            );
        }
    }

    /// The keys of known_hosts lines, `ssh-keygen -F`'s comments and a marker or a hashed host
    /// included.
    #[test]
    fn the_keys_of_known_hosts_lines_are_read() {
        let text = "# Host control22 found: line 3\ncontrol22 ssh-ed25519 AAAA1 comment\n@cert-authority *.x ssh-rsa BBBB2\n|1|abc|def ecdsa-sha2-nistp256 CCCC3\nnot a key\n";
        assert_eq!(
            keys_in(text),
            [
                ("ssh-ed25519".to_string(), "AAAA1".to_string()),
                ("ssh-rsa".to_string(), "BBBB2".to_string()),
                ("ecdsa-sha2-nistp256".to_string(), "CCCC3".to_string()),
            ]
        );
        assert!(keys_in("").is_empty());
        // The key type is the field after the hosts: a host named like a key type is a host, and
        // a different key recorded under it is not the key that was shown.
        assert_eq!(
            keys_in(
                "ssh-controller ssh-ed25519 AAAA9\n@revoked ssh-controller ssh-ed25519 AAAA8\n"
            ),
            [
                ("ssh-ed25519".to_string(), "AAAA9".to_string()),
                ("ssh-ed25519".to_string(), "AAAA8".to_string()),
            ]
        );
        assert!(keys_in("ssh-controller ssh-ed25519\n").is_empty());
    }

    /// A password refused by a destination that types it may be corrected once; one taken from the
    /// variable of the destination is not tried again; a destination whose name gives the same
    /// variable but who types its password is not held to the limit of the variable.
    #[test]
    fn the_limit_of_one_is_for_the_value_from_the_variable() {
        let source = Scripted::new(
            &[("NICO_PRE_SSH_PASSWORD_RACK_A_SITE1", "from-variable")],
            &["typed-1", "typed-2"],
        );
        let creds = Credentials::new(source);
        let owner = creds.obtain("rack-a.site1", || None).unwrap();
        assert_eq!(owner.expose(), "from-variable");
        let other = creds.obtain("rack.a-site1", || None).unwrap();
        assert_eq!(other.expose(), "typed-1");
        // The other host types, is refused once, and may type again.
        creds.forget("rack.a-site1");
        assert!(!creds.exhausted("rack.a-site1"));
        assert_eq!(
            creds.obtain("rack.a-site1", || None).unwrap().expose(),
            "typed-2"
        );
        // The owner's value was refused: that is its one attempt.
        creds.forget("rack-a.site1");
        assert!(creds.exhausted("rack-a.site1"));
    }

    /// The method to offer is `password` when listed, else `keyboard-interactive`, else none.
    #[test]
    fn the_password_method_is_read_from_the_refusal() {
        for (stderr, want) in [
            (
                "h: Permission denied (publickey,password).",
                Some("password"),
            ),
            (
                "h: Permission denied (publickey,keyboard-interactive,password).",
                Some("password"),
            ),
            (
                "h: Permission denied (publickey,keyboard-interactive).",
                Some("keyboard-interactive"),
            ),
            ("h: Permission denied (publickey).", None),
            ("Host key verification failed.", None),
        ] {
            assert_eq!(password_method(stderr), want, "{stderr}");
        }
    }

    /// The lock is held by one at a time: a second asks and waits for the first to let go.
    #[test]
    fn the_known_hosts_lock_is_held_by_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        let first = lock_known_hosts(&file).unwrap();
        let another = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("known_hosts.nico-pre.lock"))
            .unwrap();
        assert!(matches!(
            another.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(first);
        // A child another test is starting can hold a copy of the descriptor until it execs: wait
        // for the lock rather than expect it at once.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while another.try_lock().is_err() {
            assert!(
                std::time::Instant::now() < until,
                "the lock was not released"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The program that reads a hidden line is valid shell, restores the terminal on any way out,
    /// and does not read at all where there is no terminal to turn the echo off on.
    #[cfg(unix)]
    #[test]
    fn the_hidden_read_restores_the_terminal_and_needs_one() {
        use std::process::{Command, Stdio};

        assert!(HIDDEN_READ.contains("trap 'stty \"$saved\"' EXIT INT TERM HUP"));
        let valid = Command::new("sh")
            .args(["-n", "-c", HIDDEN_READ])
            .status()
            .unwrap();
        assert!(valid.success());
        let out = Command::new("sh")
            .args(["-c", HIDDEN_READ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "it read without a terminal");
        assert!(out.stdout.is_empty());
    }
}
