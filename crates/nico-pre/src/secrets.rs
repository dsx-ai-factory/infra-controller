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

//! Reads the secret a site definition points at: `{from: env, name}` or `{from: file, path}`.
//! The site definition holds the source, never the value; a check that needs the value calls
//! [`resolve`] and hands it to a command on stdin, never in an argument.
//!
//! A [`Secret`] prints as `<redacted>`, and no error here carries the value: an error names the
//! source (the variable or the file), not what it holds.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::sitedef::SecretSource;

/// A secret read from its source. Debug and Display never show it.
pub(crate) struct Secret(String);

impl Secret {
    /// A value the tool was given at run time (typed at a prompt), not read from a source.
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    /// The value, for the one place that passes it on.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Why a secret could not be read.
#[derive(Debug)]
pub(crate) enum SecretError {
    /// A source kind the tool does not read.
    Unsupported(String),
    /// The source lacks the field its kind needs (`name` for `env`, `path` for `file`).
    MissingField {
        kind: &'static str,
        field: &'static str,
    },
    /// The environment variable is unset or empty.
    EnvUnset(String),
    /// The path starts with `~/` and `HOME` is unset or empty, so it names no file.
    HomeUnset(PathBuf),
    /// The file could not be read.
    FileUnreadable { path: PathBuf, reason: String },
    /// The file holds nothing.
    FileEmpty(PathBuf),
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(kind) => {
                write!(
                    f,
                    "secret source `{kind}` is not read by this tool (use `env` or `file`)"
                )
            }
            Self::MissingField { kind, field } => {
                write!(f, "a `{kind}` secret source needs a `{field}`")
            }
            Self::EnvUnset(name) => write!(f, "environment variable {name} is unset or empty"),
            Self::HomeUnset(path) => {
                write!(
                    f,
                    "secret file {} starts with ~/ and HOME is unset or empty",
                    path.display()
                )
            }
            Self::FileUnreadable { path, reason } => {
                write!(
                    f,
                    "secret file {} is not readable: {reason}",
                    path.display()
                )
            }
            Self::FileEmpty(path) => write!(f, "secret file {} is empty", path.display()),
        }
    }
}

impl std::error::Error for SecretError {}

/// Reads the secret `source` names.
///
/// - `env`: the variable `source.name`, else `default_name` (the key a `setup.env` entry stands
///   under, for `{from: env}` written without a name). Unset or empty is an error.
/// - `file`: `source.path`, with a leading `~/` taken from `HOME` and a relative path taken from
///   `base`, the site definition's directory; a `~/` path with no `HOME` is an error, not a file
///   in `base`. One trailing newline is dropped. An empty file is an error.
/// - `vault`, and any other kind: [`SecretError::Unsupported`].
///
/// `env` reads the process environment; tests pass their own.
pub(crate) fn resolve(
    source: &SecretSource,
    base: &Path,
    default_name: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Secret, SecretError> {
    match source.from.as_str() {
        "env" => {
            let name =
                source
                    .name
                    .as_deref()
                    .or(default_name)
                    .ok_or(SecretError::MissingField {
                        kind: "env",
                        field: "name",
                    })?;
            match env(name) {
                Some(value) if !value.is_empty() => Ok(Secret(value)),
                _ => Err(SecretError::EnvUnset(name.to_string())),
            }
        }
        "file" => {
            let path = source.path.as_deref().ok_or(SecretError::MissingField {
                kind: "file",
                field: "path",
            })?;
            let path = expand(path, base, env)?;
            let text = std::fs::read_to_string(&path).map_err(|e| SecretError::FileUnreadable {
                path: path.clone(),
                // The kind of failure, not the OS message: it can quote the path but never the
                // contents, and the path is already named.
                reason: e.kind().to_string(),
            })?;
            let value = text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(&text);
            if value.is_empty() {
                return Err(SecretError::FileEmpty(path));
            }
            Ok(Secret(value.to_string()))
        }
        other => Err(SecretError::Unsupported(other.to_string())),
    }
}

/// `~/x` under `HOME` (an error when `HOME` is unset or empty), a relative path under `base`, an
/// absolute path as it is.
fn expand(
    path: &Path,
    base: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, SecretError> {
    if let Ok(rest) = path.strip_prefix("~") {
        return match env("HOME").filter(|home| !home.is_empty()) {
            Some(home) => Ok(PathBuf::from(home).join(rest)),
            None => Err(SecretError::HomeUnset(path.to_path_buf())),
        };
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(base.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(from: &str, path: Option<&str>, name: Option<&str>) -> SecretSource {
        SecretSource {
            from: from.to_string(),
            path: path.map(PathBuf::from),
            name: name.map(str::to_string),
        }
    }

    fn env_of(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let pairs = pairs.to_vec();
        move |name: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    /// An `env` source reads the named variable, falls back to the key it stands under, and
    /// fails on an unset or empty one, naming the variable and never a value.
    #[test]
    fn env_sources() {
        let env = env_of(&[("NICO_UEFI", "uefi-pass"), ("EMPTY", "")]);
        let base = Path::new("/site");
        let read = |s: &SecretSource, default| resolve(s, base, default, &env);

        let named = read(&source("env", None, Some("NICO_UEFI")), None).unwrap();
        assert_eq!(named.expose(), "uefi-pass");
        let by_key = read(&source("env", None, None), Some("NICO_UEFI")).unwrap();
        assert_eq!(by_key.expose(), "uefi-pass");

        for (src, default, want) in [
            (source("env", None, Some("NOT_SET")), None, "NOT_SET"),
            (source("env", None, Some("EMPTY")), None, "EMPTY"),
        ] {
            let err = read(&src, default).unwrap_err();
            assert!(matches!(err, SecretError::EnvUnset(_)), "{err:?}");
            assert!(err.to_string().contains(want), "{err}");
        }
        assert!(matches!(
            read(&source("env", None, None), None).unwrap_err(),
            SecretError::MissingField {
                kind: "env",
                field: "name"
            }
        ));
    }

    /// A `file` source: an absolute path, a path under the site definition's directory, and
    /// `~/` under HOME; a trailing newline is dropped and the value is otherwise as written.
    #[test]
    fn file_sources() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("abs"), "abs-pass\n").unwrap();
        std::fs::write(dir.path().join("crlf"), "win-pass\r\n").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/rel"), "rel-pass").unwrap();
        std::fs::write(dir.path().join("spaced"), " a b \n").unwrap();
        let home = dir.path().to_str().unwrap().to_string();
        let env = move |name: &str| (name == "HOME").then(|| home.clone());
        let read = |p: &str| resolve(&source("file", Some(p), None), dir.path(), None, &env);

        assert_eq!(
            read(dir.path().join("abs").to_str().unwrap())
                .unwrap()
                .expose(),
            "abs-pass"
        );
        assert_eq!(read("sub/rel").unwrap().expose(), "rel-pass");
        assert_eq!(read("~/abs").unwrap().expose(), "abs-pass");
        assert_eq!(read("crlf").unwrap().expose(), "win-pass");
        assert_eq!(read("spaced").unwrap().expose(), " a b ");
    }

    /// `~/x` without a `HOME` is an error naming the path, even where a directory called `~`
    /// holds such a file; other relative paths are unaffected.
    #[test]
    fn a_home_path_without_home_is_not_read_from_the_site_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("~")).unwrap();
        std::fs::write(dir.path().join("~/pw"), "wrong-file").unwrap();
        std::fs::write(dir.path().join("plain"), "right").unwrap();
        let source = |p: &str| source("file", Some(p), None);

        for env in [
            Box::new(|_: &str| None) as Box<dyn Fn(&str) -> Option<String>>,
            Box::new(|name: &str| (name == "HOME").then(String::new)),
        ] {
            let err = resolve(&source("~/pw"), dir.path(), None, &*env).unwrap_err();
            assert!(matches!(err, SecretError::HomeUnset(_)), "{err:?}");
            assert!(err.to_string().contains("~/pw"), "{err}");
            let ok = resolve(&source("plain"), dir.path(), None, &*env).unwrap();
            assert_eq!(ok.expose(), "right");
        }
    }

    /// A file that is missing or empty fails naming the file; a source of another kind, or one
    /// missing its field, says what is wrong.
    #[test]
    fn sources_that_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty"), "\n").unwrap();
        let env = env_of(&[]);
        let read = |s: &SecretSource| resolve(s, dir.path(), None, &env);

        let missing = read(&source("file", Some("nope"), None)).unwrap_err();
        assert!(
            matches!(missing, SecretError::FileUnreadable { .. }),
            "{missing:?}"
        );
        assert!(missing.to_string().contains("nope"), "{missing}");
        let empty = read(&source("file", Some("empty"), None)).unwrap_err();
        assert!(matches!(empty, SecretError::FileEmpty(_)), "{empty:?}");
        assert!(matches!(
            read(&source("file", None, None)).unwrap_err(),
            SecretError::MissingField {
                kind: "file",
                field: "path"
            }
        ));
        for kind in ["vault", "kms"] {
            let err = read(&source(kind, None, Some("x"))).unwrap_err();
            assert!(
                matches!(err, SecretError::Unsupported(_)),
                "{kind}: {err:?}"
            );
            assert!(err.to_string().contains(kind), "{err}");
        }
    }

    /// Nothing prints the value: not Debug, not Display, not an error.
    #[test]
    fn the_value_is_never_printed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p"), "hunter2-secret").unwrap();
        let env = env_of(&[]);
        let secret = resolve(&source("file", Some("p"), None), dir.path(), None, &env).unwrap();
        for shown in [format!("{secret:?}"), format!("{secret}")] {
            assert!(!shown.contains("hunter2"), "{shown}");
        }
        assert_eq!(secret.expose(), "hunter2-secret");
        // An unreadable file names the path, which is not the value.
        let err = resolve(
            &source("file", Some("absent"), None),
            dir.path(),
            None,
            &env,
        )
        .unwrap_err()
        .to_string();
        assert!(!err.contains("hunter2"), "{err}");
    }
}
