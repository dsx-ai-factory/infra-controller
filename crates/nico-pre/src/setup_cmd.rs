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

//! `setup.command` and the `setup.env` variables that select components, resolved the way
//! `setup.sh` resolves them. One parser, shared by the config checks and the derived-decision
//! readers, so they cannot disagree on what the command installs.

use crate::sitedef::{EnvValue, Setup};

/// `setup.command` as `setup.sh` would parse it: the switches, and the paths given
/// to the flags that take one.
#[allow(
    dead_code,
    reason = "the gate reads the component switches; the config checklist reads the paths too"
)]
pub(crate) struct SetupCommand {
    pub(crate) switches: Vec<String>,
    pub(crate) core_values: Option<String>,
    pub(crate) metallb_config: Option<String>,
    /// Whether the shell would still expand something in the operand (`$X`, `$(…)`): such an
    /// operand names no file this tool can read, where a quoted `$` is just a path character.
    pub(crate) core_values_expands: bool,
    pub(crate) metallb_config_expands: bool,
    pub(crate) site_overlay: Option<String>,
    /// `setup.env` entries that select components when no switch does.
    env_skip_dpf: bool,
    env_skip_rms: bool,
    env_skip_vault: bool,
    env_observability: bool,
    env_contour: bool,
    /// What the shell would refuse in `setup.command`: an unterminated quote, backtick,
    /// command or process substitution, or a redirection without a target.
    pub(crate) parse_error: Option<String>,
    /// A `NICO_INSTALL_DPF` or `NICO_INSTALL_RMS` value setup.sh rejects, when no skip
    /// variable or switch overrides it; the message is the one setup.sh prints.
    pub(crate) env_error: Option<String>,
    /// A word setup.sh does not accept; it exits 1 on one, a misspelled switch included.
    pub(crate) switch_error: Option<String>,
    /// Words after `setup.sh` the shell would expand that cannot be read here (`$FLAGS`
    /// with a secret or unset variable, `$(…)`): whatever they add is not compared.
    pub(crate) unexpanded: Vec<String>,
    /// A `bash -c` string this tool cannot read (a value from a source it cannot see):
    /// whether the line runs setup.sh is then unknown, not settled as "another deployer".
    pub(crate) unknown_invocation: bool,
    /// Whether any simple command on the line runs `setup.sh`; when none does (a developer
    /// site deployed by other scripts) the command decides nothing.
    runs_setup_sh: bool,
    /// The `setup.sh` word of the command that runs it, as written (`./setup.sh`,
    /// `/opt/nico/helm-prereqs/setup.sh`): its directory is where the script's default
    /// values files live.
    pub(crate) script: Option<String>,
    /// A `cd` anywhere on the line, inner `bash -c` strings included: a relative operand
    /// is then read from a directory the line does not fix.
    changes_dir: bool,
    /// The assignments and `env` controls around the invocation, outermost first.
    layers: Vec<Layer>,
}

/// One token of a command line.
#[derive(Clone, Debug)]
pub(crate) enum Token {
    /// A word, quotes and escapes resolved; a quoted `;` or `(` is a word, not an operator.
    Word(String),
    /// An unquoted control operator or parenthesis: `;`, `&`, `|`, `&&`, `||`, `(`, `)`.
    Op(String),
    /// The environment an embedded command line (`bash -c '…'`) inherits from the command
    /// around the interpreter, resolved at that boundary and placed at the start of each
    /// embedded command; outermost layer first.
    Inherits(Vec<Layer>),
}

impl Token {
    /// The token's text; a word and an operator both have one.
    #[cfg(test)]
    fn text(&self) -> Option<&str> {
        match self {
            Token::Word(w) | Token::Op(w) => Some(w),
            Token::Inherits(_) => None,
        }
    }
    fn is_op(&self) -> bool {
        matches!(self, Token::Op(_))
    }
}

/// `NAME=value` as the shell passes it: the value with quotes and escapes resolved, and
/// whether it holds a `$` or backtick the shell expands (one that was quoted or escaped is
/// literal text).
#[derive(Clone, Debug)]
struct Assignment {
    name: String,
    value: String,
    expands: bool,
    /// The variable the value names when it is one bare reference (`$X`, `"${X}"`), read
    /// from the token text, where the quoting marks still bound the name.
    reference: Option<String>,
    /// An unquoted bare reference in an `env` argument: bash splits the expansion into
    /// fields there (an assignment before the command is not split).
    split: bool,
}

/// What the words before a command's program do to the environment it inherits:
/// assignments before `env` are in the inherited environment, `env -i` and `env -u` take
/// from it, assignments on the `env` line itself are added after that.
#[derive(Clone, Debug, Default)]
pub(crate) struct Layer {
    pre: Vec<Assignment>,
    clear: bool,
    unset: Vec<String>,
    own: Vec<Assignment>,
    /// The shell that expands this layer's words: 0 for the command line, one more for
    /// each `bash -c` string around the command. The shell expands an assignment before
    /// any `env` of the same shell runs, so a reference in it is resolved among the
    /// layers of the shells outside.
    shell: u8,
    /// Which `bash -c` invocation the layer belongs to (0 for the command line): a `cd`
    /// inside one shell changes nothing for a sibling shell.
    invocation: u32,
}

impl Layer {
    /// The layers the words before a program describe: the assignments before the first
    /// `env` are the inherited environment, and every `env` invocation after that is a
    /// layer of its own, so `env A=1 env -u A cmd` removes `A` in the inner layer after
    /// the outer one set it.
    fn stack(prefix: &[&str]) -> Vec<Layer> {
        let assignments = |ws: &[&str], env_args: bool| -> Vec<Assignment> {
            ws.iter()
                .filter(|w| is_assignment(w))
                .filter_map(|w| w.split_once('='))
                .map(|(k, v)| Assignment {
                    name: k.to_string(),
                    value: unescape(v),
                    expands: expands(v),
                    reference: reference(v).map(str::to_string),
                    split: env_args && reference(v).is_some() && !marked(v, |c| c == DQUOTED),
                })
                .collect()
        };
        let env_at: Vec<usize> = prefix
            .iter()
            .enumerate()
            .filter(|(_, w)| !is_assignment(w) && basename(w) == "env")
            .map(|(i, _)| i)
            .collect();
        let first = env_at.first().copied().unwrap_or(prefix.len());
        let mut layers = vec![Layer {
            pre: assignments(&prefix[..first], false),
            ..Layer::default()
        }];
        for (n, &at) in env_at.iter().enumerate() {
            let until = env_at.get(n + 1).copied().unwrap_or(prefix.len());
            let words = &prefix[at + 1..until];
            let mut layer = Layer {
                own: assignments(words, true),
                ..Layer::default()
            };
            let mut it = words.iter().filter(|w| !is_assignment(w));
            while let Some(w) = it.next() {
                match *w {
                    "-i" | "--ignore-environment" => layer.clear = true,
                    "-u" | "--unset" => layer.unset.extend(it.next().map(|n| n.to_string())),
                    _ if w.starts_with("--unset=") => {
                        layer.unset.push(w["--unset=".len()..].to_string())
                    }
                    _ if w.starts_with("-u") && w.len() > 2 => layer.unset.push(w[2..].to_string()),
                    _ => {}
                }
            }
            layers.push(layer);
        }
        layers
    }

    /// A variable as the program sees it through this stack of layers, innermost last:
    /// an `env`-line assignment wins; a removal or a cleared environment ends the search;
    /// an inherited assignment is next; the outer layers follow, then `setup.env`, whose
    /// secret-sourced values the gate cannot read.
    /// A variable as the program sees it, with the index of the layer that supplied the
    /// value; `None` when it came from `setup.env` or nowhere. The shell expands an
    /// assignment in the environment outside its layer, so that index is where a
    /// reference in the value is followed.
    fn resolve_at<'a>(
        layers: &'a [Layer],
        name: &str,
        setup: &'a Setup,
    ) -> (Resolved<'a>, Option<Found<'a>>) {
        let last =
            |list: &'a [Assignment]| list.iter().enumerate().rev().find(|(_, a)| a.name == name);
        for (i, layer) in layers.iter().enumerate().rev() {
            if let Some((_, a)) = last(&layer.own) {
                return (
                    Resolved::Plain(&a.value),
                    Some(Found {
                        layer: i,
                        pre: None,
                        expands: a.expands,
                        bare: a.reference.as_deref(),
                        split: a.split,
                    }),
                );
            }
            if layer.clear || layer.unset.iter().any(|u| u == name) {
                return (Resolved::Absent, None);
            }
            if let Some((j, a)) = last(&layer.pre) {
                return (
                    Resolved::Plain(&a.value),
                    Some(Found {
                        layer: i,
                        pre: Some(j),
                        expands: a.expands,
                        bare: a.reference.as_deref(),
                        split: false,
                    }),
                );
            }
        }
        let from_env = match setup.env.get(name) {
            Some(EnvValue::Plain(v)) => Resolved::Plain(v.as_str()),
            Some(EnvValue::Secret(_)) => Resolved::Secret,
            None => Resolved::Absent,
        };
        (from_env, None)
    }
}

/// Where `resolve_at` found a value: the layer, and the index among its leading
/// assignments when it was one of those (an `env`-line assignment has none).
#[derive(Clone, Copy)]
struct Found<'a> {
    layer: usize,
    pre: Option<usize>,
    /// The value holds a `$` or backtick the shell expands.
    expands: bool,
    /// The variable the value names when it is one bare reference.
    bare: Option<&'a str>,
    /// The value is split into fields where it expands (an `env` argument).
    split: bool,
}

/// What a variable resolves to for the program.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Resolved<'a> {
    Plain(&'a str),
    /// Named in `setup.env` with a `{from: …}` source: present at run time, value unknown.
    Secret,
    /// Assigned a shell expression on the command line (`$(…)`, `${X:-}`): neither the value
    /// nor its presence is known here.
    Expression,
    Absent,
}

/// The variable a value made of one bare reference names (`$NAME`, `${NAME}`).
fn reference(v: &str) -> Option<&str> {
    let v = v
        .trim_start_matches([DQUOTED, BOUNDARY])
        .trim_end_matches(BOUNDARY);
    let name = v
        .strip_prefix("${")
        .and_then(|r| r.strip_suffix('}'))
        .or_else(|| v.strip_prefix('$'))?;
    let valid = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then_some(name)
}

/// `NAME=value` with a name the shell accepts.
fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
    })
}

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// Splits a command line the way a POSIX shell does for a simple command: whitespace
/// separates words, single quotes keep everything, double quotes keep everything but
/// allow backslash escapes, a backslash escapes the next character, a backslash before
/// a newline joins the lines, and an unquoted `#` at a word boundary starts a comment.
/// Unquoted control operators and parentheses are words of their own, while a `$(…)`
/// substitution stays inside its word; redirections and their targets are dropped. No expansion, no execution. An unterminated quote or a
/// redirection without a target returns what was read so far and the error.
/// Marks, in token text, an expansion the outer shell performed with a value this reading
/// cannot see (`expand_outer`): whatever quotes the inner shell puts around it, the text is
/// an expression here, never a value, and no inner assignment stands in for it.
const UNKNOWN: char = '\u{E000}';
/// Marks, in token text, a `$` the shell expands inside double quotes: the expansion is one
/// word, not split on whitespace as an unquoted one is.
const DQUOTED: char = '\u{E001}';
/// Marks, in token text, where a double-quoted span holding an expansion closed: `"$X"s`
/// names `X`, not `Xs`.
const BOUNDARY: char = '\u{E002}';

/// Whether `c` is one of the tokenizer's mark characters.
fn is_mark(c: char) -> bool {
    matches!(c, UNKNOWN | DQUOTED | BOUNDARY)
}

/// Whether token text holds a `$` or backtick the shell expands: `shell_words` keeps a
/// quoted or escaped one as `\$` or `` \` `` (and a literal backslash as `\\`), so the
/// unescaped ones are the shell's; an outer expansion marked unknown always does.
fn expands(text: &str) -> bool {
    if marked(text, |c| c == UNKNOWN) {
        return true;
    }
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '`' => return true,
            '$' if starts_expansion(chars.peek().copied()) => return true,
            _ => {}
        }
    }
    false
}

/// Whether a `$` followed by `next` begins an expansion: a name, `{`, `(`, a digit or a
/// special parameter. Before anything else (`cost$.yaml`, a trailing `$`) it is text bash
/// passes as written.
fn starts_expansion(next: Option<char>) -> bool {
    next.is_some_and(|n| {
        n.is_ascii_alphanumeric()
            || matches!(n, '_' | '{' | '(' | '?' | '@' | '*' | '#' | '$' | '!' | '-')
    })
}

/// Whether the shell would expand something in `text` outside double quotes: a `$` or
/// backtick not escaped and not marked quoted by the tokenizer. Such an expansion is
/// split into fields, so a word holding one beside other text (`$CMD"$SUFFIX"`) is not
/// one string.
fn expands_unquoted(text: &str) -> bool {
    let mut quoted = false;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let c = rest.chars().next().unwrap_or('\0');
        match c {
            '\\' => {
                i += c.len_utf8() + rest[1..].chars().next().map_or(0, char::len_utf8);
                quoted = false;
            }
            DQUOTED => {
                quoted = true;
                i += c.len_utf8();
            }
            '$' if !starts_expansion(rest[1..].chars().next()) => {
                quoted = false;
                i += 1;
            }
            '$' | '`' => {
                if !quoted {
                    return true;
                }
                // A quoted substitution's body, with its own quoting, is not this reading's.
                let len = if c == '`' {
                    backtick_len(rest)
                } else if rest.starts_with("$(") {
                    substitution_len(rest)
                } else {
                    1
                };
                i += len.max(1);
                quoted = false;
            }
            _ => {
                quoted = false;
                i += c.len_utf8();
            }
        }
    }
    false
}

/// A substitution's source as one opaque word for the inner lexer: the quotes, blanks,
/// backslashes, `$` and backticks inside it replaced, so a quote in its text (`"it's"`)
/// cannot open or close anything there; the `$(`…`)` or backticks around it stay for the
/// lexer to read it as an expression.
fn opaque(src: &str) -> String {
    let (open, body, close) = if let Some(body) = src.strip_prefix("$(") {
        ("$(", body.strip_suffix(')').unwrap_or(body), ")")
    } else if let Some(body) = src.strip_prefix('`') {
        ("`", body.strip_suffix('`').unwrap_or(body), "`")
    } else {
        ("", src, "")
    };
    let body: String = body
        .chars()
        .map(|c| {
            // Parens too: the inner lexer balances the ones around the body only; a `#`
            // would read as a comment there and swallow the closing one; an operator
            // (`${DEPLOY:-:;./setup.sh;:}`) would split the one word the shell passes.
            if matches!(
                c,
                '\'' | '"' | '\\' | '$' | '`' | '(' | ')' | '#' | ';' | '&' | '|' | '<' | '>'
            ) || c.is_whitespace()
            {
                '?'
            } else {
                c
            }
        })
        .collect();
    format!("{open}{body}{close}")
}

/// A word mixing literal text with one unquoted bare reference (`./setup.sh$FLAGS`),
/// expanded and split as the shell does when the reference has a readable plain value in
/// `layers`; `None` for any other word, left as written.
fn expand_mixed_word(w: &str, layers: &[Layer], setup: &Setup) -> Option<Vec<String>> {
    if is_assignment(w) || marked(w, |c| matches!(c, DQUOTED | UNKNOWN)) {
        return None;
    }
    let dollar = w.find('$')?;
    if dollar > 0 && w.as_bytes()[dollar - 1] == b'\\' {
        return None;
    }
    let after = &w[dollar + 1..];
    let (name, rest) = if let Some(inner) = after.strip_prefix('{') {
        let end = inner.find('}')?;
        (&inner[..end], &inner[end + 1..])
    } else {
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        (&after[..end], &after[end..])
    };
    let before = &w[..dollar];
    if reference(&format!("${name}")).is_none()
        || expands(before)
        || expands(rest)
        || (before.is_empty() && rest.is_empty())
    {
        return None;
    }
    let Resolved::Plain(v) = follow(layers, name, setup) else {
        return None;
    };
    // Only the expansion splits: its first field joins the text before it and its last
    // the text after, unless a blank at that end separates them; the literal text, a
    // quoted blank included, stays whole.
    const IFS: [char; 3] = [' ', '\t', '\n'];
    let (before, rest) = (unescape(before), unescape(rest));
    if !v.contains(IFS) {
        return Some(vec![format!("{before}{v}{rest}")]);
    }
    let mut parts: Vec<&str> = fields(v).collect();
    let mut words: Vec<String> = Vec::new();
    let mut first = before;
    if !v.starts_with(IFS) && !parts.is_empty() {
        first.push_str(parts.remove(0));
    }
    let mut last = rest;
    if !v.ends_with(IFS) && !parts.is_empty() {
        last.insert_str(0, parts.pop().unwrap_or_default());
    }
    if !first.is_empty() {
        words.push(first);
    }
    words.extend(parts.into_iter().map(str::to_string));
    if !last.is_empty() {
        words.push(last);
    }
    Some(words)
}

/// Text as a token the shell expands no further: its `$`, backticks and backslashes
/// escaped, so a later pass reads it as written (`unescape` restores it).
fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '$' | '`' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Whether `text` carries a mark `shell_words` set, not a character of the user's own text
/// that happens to be one (those are kept escaped).
fn marked(text: &str, mark: impl Fn(char) -> bool) -> bool {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if mark(c) {
            return true;
        }
    }
    false
}

/// `text` without the unknown marks, the escaped characters kept as written.
fn without_unknown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                out.push(c);
                out.extend(chars.next());
            }
            UNKNOWN => {}
            other => out.push(other),
        }
    }
    out
}

/// Token text as the shell passes it: the escapes `shell_words` keeps resolved, and the
/// quoting mark dropped (the unknown mark stays: the text is no value).
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().unwrap_or('\\')),
            DQUOTED | BOUNDARY => {}
            other => out.push(other),
        }
    }
    out
}

/// The fields an unquoted expansion splits into under bash's default `IFS`: space, tab
/// and newline, not every Unicode space.
fn fields(v: &str) -> impl Iterator<Item = &str> {
    v.split([' ', '\t', '\n']).filter(|s| !s.is_empty())
}

/// Whether a word ending in `$` ends in one the shell expands, not an escaped `\$`.
fn dollar_expands(word: &str) -> bool {
    word.strip_suffix('$')
        .is_some_and(|s| (s.len() - s.trim_end_matches('\\').len()) % 2 == 0)
}

/// The length of the `$(…)` substitution `s` starts with, its body opaque: nested
/// parentheses, quotes and escapes are honoured; an unterminated one runs to the end.
fn substitution_len(s: &str) -> usize {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    // A `#` that begins a word starts a comment to the end of the line, as the lexer reads
    // it: quotes and parentheses inside mean nothing.
    let mut at_word_start = false;
    let mut it = s.char_indices();
    while let Some((i, c)) = it.next() {
        if quote.is_none() && at_word_start && c == '#' {
            for (_, n) in it.by_ref() {
                if n == '\n' {
                    break;
                }
            }
            at_word_start = true;
            continue;
        }
        at_word_start =
            quote.is_none() && (c.is_whitespace() || matches!(c, ';' | '&' | '|' | '('));
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                it.next();
            }
            (Some(_), _) => {}
            (None, '\\') => {
                it.next();
            }
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    s.len()
}

/// The length of the backtick substitution `s` starts with, up to and including the
/// closing backtick (escapes honoured); an unterminated one runs to the end.
fn backtick_len(s: &str) -> usize {
    let mut it = s.char_indices().skip(1);
    while let Some((i, c)) = it.next() {
        match c {
            '\\' => {
                it.next();
            }
            '`' => return i + 1,
            _ => {}
        }
    }
    s.len()
}

/// A `bash -c` string as the inner shell receives it: the outer shell has expanded every
/// `$NAME` and `${NAME}` it holds unquoted or in double quotes, in its own environment
/// (`layers`, then `setup.env`), and passed quoted or escaped text as written. A plain
/// value is substituted and re-read by the inner shell, as the shell does; an absent
/// variable expands to nothing; a secret or an expression is unknown here and stays so
/// through the inner reading, whatever the inner layers assign to the name. A command
/// substitution is opaque: its body is passed as written for the inner reading to see as
/// an expression. Anything else (`${X:-}`, `$1`) stays as written.
fn expand_outer(script: &str, layers: &[Layer], setup: &Setup) -> String {
    let mut out = String::with_capacity(script.len());
    let mut rest = script;
    while let Some(i) = rest.find(['\\', '$', '`', DQUOTED, BOUNDARY]) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        // The outer quoting marks mean nothing to the inner shell, which reads its own.
        if let Some(after) = rest.strip_prefix([DQUOTED, BOUNDARY]) {
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix('\\') {
            let mut chars = after.chars();
            if let Some(c) = chars.next() {
                // The user's own mark character stays escaped for the inner reading.
                if is_mark(c) {
                    out.push('\\');
                }
                out.push(c);
            }
            rest = chars.as_str();
            continue;
        }
        // The outer shell runs a substitution and passes its output, unknown here: marked
        // so, whatever quotes the inner shell puts around it.
        if rest.starts_with("$(") || rest.starts_with('`') {
            let len = if rest.starts_with('`') {
                backtick_len(rest)
            } else {
                substitution_len(rest)
            };
            out.push(UNKNOWN);
            out.push_str(&opaque(&rest[..len]));
            rest = &rest[len..];
            continue;
        }
        let after = &rest[1..];
        let (name, len) = if let Some(inner) = after.strip_prefix('{') {
            match inner.find('}') {
                Some(end) => (&inner[..end], end + 3),
                None => ("", 0),
            }
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], end + 1)
        };
        match reference(&format!("${name}")) {
            Some(name) => {
                // Followed where the stored value is itself a reference (`RUN="$RUN_ALIAS"`).
                match follow(layers, name, setup) {
                    Resolved::Plain(v) => out.push_str(v),
                    Resolved::Absent => {}
                    Resolved::Secret | Resolved::Expression => {
                        out.push(UNKNOWN);
                        out.push_str(&rest[..len]);
                    }
                }
                rest = &rest[len..];
            }
            None => {
                // `${X:-v}`, `$1`, `$?` and the like: the outer shell expands them to a
                // value not known here; a `$` that begins no expansion is text.
                let len = if let Some(inner) = after.strip_prefix('{') {
                    inner.find('}').map_or(after.len(), |e| e + 2)
                } else if after.starts_with(|c: char| c.is_ascii_digit() || "?@*#!$-".contains(c)) {
                    1
                } else {
                    0
                };
                if len > 0 {
                    // Opaque: the words inside (`${X:-echo ./setup.sh}`) are not the
                    // command's, whatever the expansion yields.
                    out.push(UNKNOWN);
                    out.push_str(&opaque(&rest[..len + 1]));
                    rest = &rest[len + 1..];
                } else {
                    out.push('$');
                    rest = after;
                }
            }
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn shell_words(line: &str) -> (Vec<Token>, Option<String>) {
    lex(line, true)
}

/// `shell_words` over a command line the user wrote (`user_text`), where a mark character
/// is the user's own text, kept escaped, or over the string the outer shell built for an
/// inner shell, where a bare mark is the tool's and the user's text comes escaped.
fn lex(line: &str, user_text: bool) -> (Vec<Token>, Option<String>) {
    /// Reads a parenthesised body verbatim into `word` up to and including the `)` that
    /// closes it, honouring nested parentheses, quotes and backslash escapes, as in
    /// `$(…)`, `>(…)` and `<(…)`. Returns whether the body was closed.
    fn read_balanced(
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        word: &mut String,
    ) -> bool {
        let mut depth = 1usize;
        // A `#` that begins a word inside the substitution starts a comment to the end of
        // its line; quotes and parentheses inside it mean nothing.
        let mut at_word_start = true;
        while let Some(q) = chars.next() {
            word.push(q);
            let starts_word = at_word_start;
            at_word_start = q.is_whitespace() || matches!(q, ';' | '&' | '|' | '(');
            if q == '#' && starts_word {
                for n in chars.by_ref() {
                    word.push(n);
                    if n == '\n' {
                        break;
                    }
                }
                at_word_start = true;
                continue;
            }
            match q {
                '\\' => word.extend(chars.next()),
                '\'' => {
                    for n in chars.by_ref() {
                        word.push(n);
                        if n == '\'' {
                            break;
                        }
                    }
                }
                '"' => {
                    while let Some(n) = chars.next() {
                        word.push(n);
                        if n == '\\' {
                            word.extend(chars.next());
                        } else if n == '$' && chars.peek() == Some(&'(') {
                            // A substitution inside the quotes has quotes of its own.
                            word.extend(chars.next());
                            if !read_balanced(chars, word) {
                                return false;
                            }
                        } else if n == '"' {
                            break;
                        }
                    }
                }
                '`' => {
                    if !read_backticks(chars, word) {
                        return false;
                    }
                }
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
    /// Reads a backtick substitution verbatim into `word` up to and including the closing
    /// backtick, honouring backslash escapes. Returns whether it was closed.
    fn read_backticks(
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        word: &mut String,
    ) -> bool {
        while let Some(q) = chars.next() {
            word.push(q);
            match q {
                '\\' => word.extend(chars.next()),
                '`' => return true,
                _ => {}
            }
        }
        false
    }
    let mut words: Vec<Token> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars().peekable();
    let mut error = None;
    // The word after a redirection operator is its target, not an argument.
    let mut drop_next_word = false;
    // Whether any part of the current word was quoted or escaped: `"2">f` is an argument
    // `2` and a redirection, not descriptor 2 redirected.
    let mut word_quoted = false;
    let ends_command = |words: &[Token]| matches!(words.last(), Some(Token::Op(o)) if o == ";");
    let finish = |words: &mut Vec<Token>, word: &mut String, drop: &mut bool, quoted: &mut bool| {
        *quoted = false;
        if *drop {
            word.clear();
            *drop = false;
        } else {
            words.push(Token::Word(std::mem::take(word)));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    finish(&mut words, &mut word, &mut drop_next_word, &mut word_quoted);
                    in_word = false;
                }
                // An unescaped newline ends the command like `;` does, and a redirection
                // still waiting for its target is the shell's error.
                if c == '\n' {
                    if drop_next_word {
                        error.get_or_insert_with(|| "redirection without a target".to_string());
                        drop_next_word = false;
                    }
                    if !words.is_empty() && !ends_command(&words) {
                        words.push(Token::Op(";".to_string()));
                    }
                }
            }
            '\\' => match chars.next() {
                // A continuation joins the lines; it is not part of any word.
                Some('\n') => {}
                // An escaped `$`, backtick or backslash is literal text, kept escaped so
                // the readers tell it from one the shell expands (`expands`, `unescape`);
                // a character the tokenizer uses as a mark likewise.
                Some(next @ ('$' | '`' | '\\' | UNKNOWN | DQUOTED | BOUNDARY)) => {
                    in_word = true;
                    word_quoted = true;
                    word.push('\\');
                    word.push(next);
                }
                Some(next) => {
                    in_word = true;
                    word_quoted = true;
                    word.push(next);
                }
                None => in_word = true,
            },
            // `>(…)` and `<(…)` are process substitutions: one word, kept verbatim, dropped
            // like any other target when a redirection precedes it (`> >(tee log)`).
            '<' | '>' if chars.peek() == Some(&'(') => {
                if in_word {
                    finish(&mut words, &mut word, &mut drop_next_word, &mut word_quoted);
                }
                chars.next();
                word.push(c);
                word.push('(');
                if !read_balanced(&mut chars, &mut word) {
                    error.get_or_insert_with(|| "unterminated process substitution".to_string());
                }
                in_word = true;
                word_quoted = true;
            }
            // Unquoted redirections (`>file`, `2>&1`, `&>file`, `<file`) end the word before
            // them and swallow their target; a leading descriptor number belongs to them.
            '<' | '>' => {
                if in_word && (word_quoted || !word.chars().all(|c| c.is_ascii_digit())) {
                    finish(&mut words, &mut word, &mut drop_next_word, &mut word_quoted);
                }
                word.clear();
                word_quoted = false;
                in_word = false;
                let mut more = 0usize;
                while let Some(&next) = chars.peek()
                    && matches!(next, '>' | '<')
                {
                    chars.next();
                    more += usize::from(next == c);
                }
                // A here-document's body (`<<`, `<<-`) would read as commands; the gate
                // refuses the line rather than guess where the body ends. A here-string
                // (`<<<`) has no body and is an ordinary redirection.
                if c == '<' && more == 1 {
                    error.get_or_insert_with(|| {
                        "here-documents are not supported in setup.command".to_string()
                    });
                }
                // `>|` overrides `noclobber`; the `|` belongs to the redirection.
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                // `>&2` duplicates a descriptor and names no file; `>& file` does.
                if chars.peek() == Some(&'&') {
                    chars.next();
                    if chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_digit() || *c == '-')
                    {
                        while chars
                            .peek()
                            .is_some_and(|c| c.is_ascii_digit() || *c == '-')
                        {
                            chars.next();
                        }
                        continue;
                    }
                }
                drop_next_word = true;
            }
            '&' if chars.peek() == Some(&'>') => {
                if in_word {
                    finish(&mut words, &mut word, &mut drop_next_word, &mut word_quoted);
                    in_word = false;
                }
                while matches!(chars.peek(), Some('>')) {
                    chars.next();
                }
                drop_next_word = true;
            }
            // `$(…)` is part of its word, nesting included; it is kept verbatim, unexpanded.
            '(' if in_word && dollar_expands(&word) => {
                word.push('(');
                if !read_balanced(&mut chars, &mut word) {
                    error.get_or_insert_with(|| "unterminated command substitution".to_string());
                }
            }
            // Unquoted control operators and parentheses are words of their own, attached
            // or not (`--skip-rms;` is the switch and then `;`, `--skip-rms)` likewise).
            ';' | '&' | '|' | '(' | ')' => {
                if in_word {
                    finish(&mut words, &mut word, &mut drop_next_word, &mut word_quoted);
                    in_word = false;
                }
                // A redirection with no target before the operator is the shell's error;
                // the next command's first word is not it.
                if drop_next_word {
                    error.get_or_insert_with(|| "redirection without a target".to_string());
                    drop_next_word = false;
                }
                let mut op = String::from(c);
                if (c == '&' || c == '|') && chars.peek() == Some(&c) {
                    op.push(c);
                    chars.next();
                }
                words.push(Token::Op(op));
            }
            // An unquoted `#` at a word boundary comments out the rest of its line only;
            // the line's end still ends the command.
            '#' if !in_word => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        if drop_next_word {
                            error.get_or_insert_with(|| "redirection without a target".to_string());
                            drop_next_word = false;
                        }
                        if !words.is_empty() && !ends_command(&words) {
                            words.push(Token::Op(";".to_string()));
                        }
                        break;
                    }
                }
            }
            '\'' => {
                // Quoted text after an expansion ends the name it expands (`$TAG'prod'`).
                if expands(&word) {
                    word.push(BOUNDARY);
                }
                in_word = true;
                word_quoted = true;
                let mut closed = false;
                while let Some(q) = chars.next() {
                    if q == '\'' {
                        closed = true;
                        break;
                    }
                    // Literal text: a `$`, backtick or backslash is kept escaped. A mark
                    // character is the user's text in the command line, kept escaped; in
                    // a string the outer shell built it is a mark, bare, or the user's
                    // text, escaped already.
                    match q {
                        '\\' if !user_text && chars.peek().is_some_and(|n| is_mark(*n)) => {
                            word.push('\\');
                            word.extend(chars.next());
                            continue;
                        }
                        '$' | '`' | '\\' => word.push('\\'),
                        _ if user_text && is_mark(q) => word.push('\\'),
                        _ => {}
                    }
                    word.push(q);
                }
                if !closed {
                    error = Some("unterminated single quote".to_string());
                }
                // An explicit empty quote before an expansion (`''$EMPTY`) keeps the word
                // when the expansion is empty, as one after it does.
                if word.is_empty() && chars.peek() == Some(&'$') {
                    word.push(BOUNDARY);
                }
            }
            '"' => {
                if expands(&word) {
                    word.push(BOUNDARY);
                }
                in_word = true;
                word_quoted = true;
                let mut closed = false;
                // An expansion inside the quotes ends where they close: `"$X"s` names `X`.
                let mut expanded_inside = false;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => {
                            if expanded_inside {
                                word.push(BOUNDARY);
                            }
                            closed = true;
                            break;
                        }
                        // A backtick substitution inside the quotes is kept verbatim too,
                        // marked as quoted like any expansion here.
                        '`' => {
                            expanded_inside = true;
                            word.push(DQUOTED);
                            word.push('`');
                            if !read_backticks(&mut chars, &mut word) {
                                error.get_or_insert_with(|| {
                                    "unterminated backtick substitution".to_string()
                                });
                            }
                        }
                        // A substitution keeps its own quotes; it is kept verbatim, marked
                        // as quoted like any expansion here.
                        '$' if chars.peek() == Some(&'(') => {
                            expanded_inside = true;
                            word.push(DQUOTED);
                            word.push('$');
                            word.extend(chars.next());
                            if !read_balanced(&mut chars, &mut word) {
                                error.get_or_insert_with(|| {
                                    "unterminated command substitution".to_string()
                                });
                            }
                        }
                        // Inside double quotes a backslash escapes only `$`, a backtick,
                        // `"`, `\` and the newline; elsewhere it is kept as text.
                        '\\' => match chars.next() {
                            Some('\n') => {}
                            Some('"') => word.push('"'),
                            // An escaped `$`, backtick or backslash is literal text, kept
                            // escaped; before any other character the backslash stays,
                            // itself literal.
                            Some(next @ ('$' | '`' | '\\')) => {
                                word.push('\\');
                                word.push(next);
                            }
                            // A mark character after the backslash: in the command line
                            // the user's literal backslash and text; in a string the outer
                            // shell built, the user's text, escaped there.
                            Some(next) if is_mark(next) => {
                                if user_text {
                                    word.push('\\');
                                    word.push('\\');
                                }
                                word.push('\\');
                                word.push(next);
                            }
                            Some(next) => {
                                word.push('\\');
                                word.push('\\');
                                word.push(next);
                            }
                            None => word.push('\\'),
                        },
                        // A `$` the shell expands inside the quotes: marked, so the
                        // expansion is read as one word; `$$` (the process id) as one.
                        '$' => {
                            expanded_inside = true;
                            word.push(DQUOTED);
                            word.push('$');
                            if chars.peek() == Some(&'$') {
                                word.extend(chars.next());
                            }
                        }
                        // A mark character in the command line is the user's text, kept
                        // escaped; in a string the outer shell built it is a mark.
                        other if user_text && is_mark(other) => {
                            word.push('\\');
                            word.push(other);
                        }
                        other => word.push(other),
                    }
                }
                if !closed {
                    error = Some("unterminated double quote".to_string());
                }
                if word.is_empty() && chars.peek() == Some(&'$') {
                    word.push(BOUNDARY);
                }
            }
            // A backtick substitution is part of its word, kept verbatim like `$(…)`; a `;`
            // or `#` inside it is not a boundary or a comment.
            '`' => {
                in_word = true;
                word_quoted = true;
                word.push('`');
                if !read_backticks(&mut chars, &mut word) {
                    error.get_or_insert_with(|| "unterminated backtick substitution".to_string());
                }
            }
            // A mark character in the command line is the user's text, kept escaped; in a
            // string the outer shell built it is a mark.
            other if user_text && is_mark(other) => {
                in_word = true;
                word.push('\\');
                word.push(other);
            }
            other => {
                in_word = true;
                word.push(other);
            }
        }
    }
    if in_word {
        finish(&mut words, &mut word, &mut drop_next_word, &mut word_quoted);
    }
    if drop_next_word {
        error.get_or_insert_with(|| "redirection without a target".to_string());
    }
    (words, error)
}

#[allow(
    dead_code,
    reason = "the gate reads the component switches; the config checklist reads the rest"
)]
impl SetupCommand {
    /// The command as `setup.sh` reads it, with `setup.env` for the variables that select
    /// components (`NICO_SKIP_DPF`, `NICO_INSTALL_DPF`, `NICO_SKIP_RMS`, `NICO_INSTALL_RMS`,
    /// `WITH_OBSERVABILITY`, `NICO_INSTALL_CONTOUR`); a switch wins over its variable.
    pub(crate) fn parse(setup: &Setup) -> Self {
        let (tokens, parse_error) = shell_words(&setup.command);
        // The switches belong to the simple command that runs setup.sh. The line may `cd`
        // first, or reach the script through `env`, `sudo`, `nohup` or an interpreter with
        // options of their own, so the script is found by name within its command, and
        // every `NAME=value` word before it is an assignment it will see. A command runs
        // the script when only wrappers and their arguments stand before it; `test -x
        // ./setup.sh`, `rm ./setup.sh` or `env test -x ./setup.sh` merely name it. When no
        // command on the line qualifies (an unlisted wrapper), the first one naming it is
        // taken, so a line that names setup.sh is never silently ignored.
        const WRAPPERS: [&str; 16] = [
            "env", "sudo", "doas", "nohup", "time", "nice", "ionice", "timeout", "stdbuf",
            "setsid", "exec", "command", "bash", "sh", "dash", "zsh",
        ];
        // A command invokes the script when only wrappers, their options and operands
        // stand before it. An option's operand follows the option (`-o pipefail`, `-k 10`,
        // `-u name`); `timeout` also takes a bare duration. `env test -x ./setup.sh`
        // fails here at `test`, so a wrapped guard is still a reference.
        let is_invocation = |before: &[&str]| {
            let mut after_option = false;
            let mut positional = 0usize;
            for w in before {
                if WRAPPERS.contains(&basename(w)) {
                    positional = usize::from(basename(w) == "timeout");
                    after_option = false;
                } else if w.starts_with(['-', '+']) {
                    after_option = true;
                } else if after_option {
                    after_option = false;
                } else if positional > 0 {
                    positional -= 1;
                } else {
                    return false;
                }
            }
            true
        };
        // A command's prefix: the layers an embedded command inherits, and its words.
        fn prefix_of(tokens: &[Token]) -> (Vec<Layer>, Vec<&str>) {
            let mut layers = Vec::new();
            let mut words = Vec::new();
            for t in tokens {
                match t {
                    Token::Inherits(l) => layers.clone_from(l),
                    Token::Word(w) => words.push(w.as_str()),
                    Token::Op(_) => {}
                }
            }
            (layers, words)
        }
        fn non_assignments<'a>(words: &[&'a str]) -> Vec<&'a str> {
            words
                .iter()
                .copied()
                .filter(|w| !is_assignment(w))
                .collect()
        }
        // `bash -c '…'` in command position runs the string as a command line of its own:
        // its words replace the interpreter's, every command inside inherits the
        // environment the words around the interpreter describe, resolved at that
        // boundary, and anything after the string is `$0` and positional parameters, not
        // switches. A `bash` that is another command's argument is left alone.
        // What an interpreter in command position does with what follows it.
        enum Interpreter<'a> {
            /// `-c`: runs the string, the first word after the option clusters (`-c`,
            /// `-lc`, `-l -c`, `-xe -c`); the count is the words up to and including it.
            Runs(usize, &'a str),
            /// `-n` in a cluster: reads without running, so the command does nothing.
            NoExec,
            /// Anything else, including an option with an operand (`-o pipefail`): the
            /// words are left alone.
            Other,
        }
        // Option clusters are read in order: a `-` cluster sets its letters, a `+` cluster
        // clears them (`-n +n` runs after all), and the outcome is decided at the first
        // word that is not a cluster, or at the end of the command.
        fn interpreter_does(words: &[Token]) -> Interpreter<'_> {
            let mut has_c = false;
            let mut no_exec = false;
            let mut n = 0;
            while let Some(Token::Word(w)) = words.get(n) {
                let cluster = w.len() > 1
                    && w.starts_with(['-', '+'])
                    && w[1..].chars().all(|c| c.is_ascii_alphabetic());
                if !cluster {
                    break;
                }
                let sets = w.starts_with('-');
                if w.contains('n') {
                    no_exec = sets;
                }
                if w.contains('c') {
                    has_c = sets;
                }
                n += 1;
            }
            // `--` ends the options; the string follows it.
            if matches!(words.get(n), Some(Token::Word(w)) if w == "--") {
                n += 1;
            }
            match words.get(n) {
                _ if no_exec => Interpreter::NoExec,
                Some(Token::Word(w)) if has_c => Interpreter::Runs(n + 1, w.as_str()),
                _ => Interpreter::Other,
            }
        }
        let mut parse_error = parse_error;
        let mut unknown_invocation = false;
        let mut invocations: u32 = 0;
        let mut expanded: Vec<Token> = Vec::with_capacity(tokens.len());
        let mut i = 0;
        while i < tokens.len() {
            let start = expanded.iter().rposition(Token::is_op).map_or(0, |p| p + 1);
            let (outer_layers, prefix) = prefix_of(&expanded[start..]);
            let interpreter = matches!(&tokens[i], Token::Word(w)
                if matches!(basename(w), "bash" | "sh" | "dash" | "zsh"));
            let does = if interpreter && is_invocation(&non_assignments(&prefix)) {
                interpreter_does(&tokens[i + 1..])
            } else {
                Interpreter::Other
            };
            match does {
                Interpreter::Runs(mut skip, mut script) => {
                    // An unquoted expansion with nothing in it produces no argument: the
                    // string is the word after it (`bash -c $EMPTY './setup.sh'`).
                    let vanishes = |tok: &str| -> bool {
                        // Double quotes or an explicit empty quote keep an empty string.
                        !marked(tok, |c| matches!(c, DQUOTED | BOUNDARY))
                            && reference(tok).is_some_and(|name| {
                                match Layer::resolve_at(&outer_layers, name, setup).0 {
                                    Resolved::Absent => true,
                                    Resolved::Plain(v) => fields(v).next().is_none(),
                                    _ => false,
                                }
                            })
                    };
                    while vanishes(script) {
                        match tokens.get(i + 1 + skip) {
                            Some(Token::Word(w)) => {
                                script = w.as_str();
                                skip += 1;
                            }
                            _ => break,
                        }
                    }
                    // Every operand gone: bash has no command string.
                    if vanishes(script) {
                        parse_error.get_or_insert_with(|| {
                            "bash -c has no command string: its operand expands to nothing"
                                .to_string()
                        });
                    }
                    // The string the inner shell reads. A token the outer shell expands
                    // in double quotes, or not at all, is that expansion. An unquoted
                    // bare reference is split by the outer shell: its first word is the
                    // string, passed as written (the inner shell expands what it holds),
                    // the rest `$0` and positional parameters. An unquoted word mixing a
                    // reference with other text splits in ways not modelled here, as does
                    // a value this reading cannot see: the string is then unknown.
                    let script: String = if !expands_unquoted(script) {
                        expand_outer(script, &outer_layers, setup)
                    } else if let Some(name) = reference(script) {
                        match Layer::resolve_at(&outer_layers, name, setup).0 {
                            Resolved::Plain(v) => fields(v).next().unwrap_or("").to_string(),
                            // Unset: the explicit empty quote beside it is an empty string.
                            Resolved::Absent => String::new(),
                            _ => UNKNOWN.to_string(),
                        }
                    } else {
                        UNKNOWN.to_string()
                    };
                    let (inner, err) = lex(&script, false);
                    if parse_error.is_none() {
                        parse_error = err;
                    }
                    // A program word this tool cannot read (a `"$DEPLOY"` from a secret,
                    // behind `env` or another wrapper too): whether the string runs
                    // setup.sh is unknown, not settled. The word is read in the inner
                    // shell's environment: the layers around the interpreter and the
                    // assignments on its own line, not those on the inner command.
                    let inner_env: Vec<Layer> = outer_layers
                        .iter()
                        .cloned()
                        .chain(Layer::stack(&prefix))
                        .collect();
                    for seg in inner.split(Token::is_op) {
                        // Past the wrappers, their options and an option's operand (`-u NAME`).
                        let mut takes_operand = false;
                        // `timeout` takes a bare duration before its command.
                        let mut positional = 0usize;
                        let program = seg
                            .iter()
                            .filter_map(|t| match t {
                                Token::Word(w) if !is_assignment(w) => Some(w.as_str()),
                                _ => None,
                            })
                            .find(|w| {
                                if takes_operand {
                                    takes_operand = false;
                                    return false;
                                }
                                if WRAPPERS.contains(&basename(w)) {
                                    positional = usize::from(basename(w) == "timeout");
                                    return false;
                                }
                                if w.starts_with('-') {
                                    takes_operand = matches!(*w, "-u" | "--unset");
                                    return false;
                                }
                                if positional > 0 {
                                    positional -= 1;
                                    return false;
                                }
                                true
                            });
                        unknown_invocation |= program.is_some_and(|w| {
                            marked(&expand_outer(w, &inner_env, setup), |c| c == UNKNOWN)
                        });
                    }
                    let mut layers = outer_layers;
                    let shell = layers.last().map_or(0, |l| l.shell + 1);
                    invocations += 1;
                    let invocation = invocations;
                    layers.extend(Layer::stack(&prefix).into_iter().map(|l| Layer {
                        shell,
                        invocation,
                        ..l
                    }));
                    expanded.truncate(start);
                    let mut at_segment_start = true;
                    for t in inner {
                        if t.is_op() {
                            at_segment_start = true;
                        } else if at_segment_start {
                            expanded.push(Token::Inherits(layers.clone()));
                            at_segment_start = false;
                        }
                        // A word mixing text with one readable reference (`./setup.sh$FLAGS`)
                        // is expanded and split as the inner shell splits it.
                        // The result is text the shell expands no further: kept escaped,
                        // so the argument pass reads it as written.
                        if let Token::Word(w) = &t
                            && let Some(words) = expand_mixed_word(w, &layers, setup)
                        {
                            expanded.extend(words.iter().map(|w| Token::Word(literal(w))));
                            continue;
                        }
                        expanded.push(t);
                    }
                    i += 1 + skip;
                    while i < tokens.len() && !tokens[i].is_op() {
                        i += 1;
                    }
                }
                // A command that runs nothing cannot name the script that runs: it is
                // dropped, prefix included, so a line with only `bash -n ./setup.sh` is
                // one that does not run setup.sh.
                Interpreter::NoExec => {
                    expanded.truncate(start);
                    while i < tokens.len() && !tokens[i].is_op() {
                        i += 1;
                    }
                }
                Interpreter::Other => {
                    expanded.push(tokens[i].clone());
                    i += 1;
                }
            }
        }
        // A `cd` in command position (the first word of a simple command after its
        // assignments) in a command before the one that runs setup.sh, inner shells
        // included, moves where a relative operand is read from; one after it changes
        // nothing setup.sh has already read, and an argument spelled `cd` nothing at all.
        // A `cd` on the command line (shell 0) reaches every later command; one inside a
        // `bash -c` reaches the later commands of that shell and the shells it runs, whose
        // layers carry its mark, and not a sibling shell or the parent.
        // Marks by invocation (0 is the command line, whose `cd` reaches every later
        // command) and by the subshells open around them: a `cd` inside `( ... )` ends with
        // the parenthesis.
        let mut cd_before: Vec<bool> = Vec::new();
        let mut cd_marks: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut subshells: Vec<u32> = Vec::new();
        let mut next_subshell: u32 = 0;
        let mut start = 0;
        let mut ops = expanded.iter().enumerate().filter(|(_, t)| t.is_op());
        loop {
            let (end, op) = match ops.next() {
                Some((idx, Token::Op(op))) => (idx, Some(op.as_str())),
                _ => (expanded.len(), None),
            };
            let seg = &expanded[start..end];
            let (layers, _) = prefix_of(seg);
            let here = layers.last().map_or(0, |l| l.invocation);
            let affected = cd_marks.iter().any(|(m, scope)| {
                (*m == 0 || layers.iter().any(|l| l.invocation == *m))
                    && subshells.starts_with(scope)
            });
            cd_before.push(affected);
            let program = seg.iter().find_map(|t| match t {
                Token::Word(w) if !is_assignment(w) => Some(w.as_str()),
                _ => None,
            });
            // A `cd` ended by `&` ran in a background subshell: the foreground keeps its
            // directory.
            if program == Some("cd") && op != Some("&") {
                cd_marks.push((here, subshells.clone()));
            }
            match op {
                Some("(") => {
                    next_subshell += 1;
                    subshells.push(next_subshell);
                }
                Some(")") => {
                    subshells.pop();
                }
                Some(_) => {}
                None => break,
            }
            start = end + 1;
        }
        /// A simple command on the line that names setup.sh.
        struct Naming {
            layers: Vec<Layer>,
            script: String,
            /// The words after the program, each with whether it is a field of the expanded
            /// program word (`$RUN` = `./setup.sh --core-values $VALUES`): bash expands a
            /// word once, so such a field is passed as it is, a `$` in it text.
            args: Vec<(String, bool)>,
            invokes: bool,
            /// A `cd` ran before this command.
            cd_before: bool,
        }
        let naming: Vec<Naming> = expanded
            .split(Token::is_op)
            .enumerate()
            .filter_map(|(k, seg)| {
                let (mut layers, words) = prefix_of(seg);
                // Each word as the shell passes it: a readable expansion in it
                // (`"$DIR/setup.sh"`) resolved in the enclosing shells' environment (an
                // assignment on the same command does not reach its own words); an
                // unquoted bare reference (`$RUN`) splits into fields, the first the
                // program and the rest its switches.
                let passed: Vec<Option<Vec<String>>> = words
                    .iter()
                    .map(|w| {
                        if is_assignment(w) {
                            return None;
                        }
                        if expands_unquoted(w)
                            && let Some(name) = reference(w)
                        {
                            return Some(match follow(&layers, name, setup) {
                                Resolved::Plain(v) => fields(v).map(str::to_string).collect(),
                                Resolved::Absent => Vec::new(),
                                _ => vec![expand_outer(w, &layers, setup)],
                            });
                        }
                        Some(vec![expand_outer(w, &layers, setup)])
                    })
                    .collect();
                let (at, field) = passed.iter().enumerate().find_map(|(i, p)| {
                    p.as_ref()?
                        .iter()
                        .position(|f| basename(f) == "setup.sh")
                        .map(|k| (i, k))
                })?;
                let before = non_assignments(&words[..at]);
                let shell = layers.last().map_or(0, |l| l.shell + 1);
                layers.extend(
                    Layer::stack(&words[..at])
                        .into_iter()
                        .map(|l| Layer { shell, ..l }),
                );
                let program = &passed[at].as_ref().expect("a program word")[field];
                Some(Naming {
                    layers,
                    // The resolved path when every expansion in it was readable.
                    script: if marked(program, |c| c == UNKNOWN) {
                        unescape(words[at])
                    } else {
                        program.clone()
                    },
                    // The fields after the program in its own word, then the words after it.
                    args: passed[at].as_ref().expect("a program word")[field + 1..]
                        .iter()
                        .map(|f| (f.clone(), true))
                        .chain(words[at + 1..].iter().map(|w| (w.to_string(), false)))
                        .collect(),
                    invokes: is_invocation(&before),
                    cd_before: cd_before[k],
                })
            })
            .collect();
        let segment = naming
            .iter()
            .position(|n| n.invokes)
            .or_else(|| (!naming.is_empty()).then_some(0))
            .map(|i| &naming[i]);
        let runs_setup_sh = segment.is_some();
        let changes_dir = segment.is_some_and(|n| n.cd_before);
        // A variable as setup.sh will see it, through every layer of assignments and `env`
        // controls around it, then `setup.env`.
        let source =
            |name: &str| segment.map_or(Resolved::Absent, |n| follow(&n.layers, name, setup));
        // The shell expands the words after setup.sh before setup.sh reads them, in the
        // shell's own environment: the layers of the shells outside this command's (an
        // outer `env` around a `bash -c`), then `setup.env`. A bare reference to a plain
        // value becomes the words an unquoted expansion yields, none for an empty value,
        // so an option takes the operand setup.sh will see. Any other expression stays a
        // word of its own: as an operand it is the value as written; in switch position it
        // is reported below as not readable, not refused.
        let shell_env = |name: &str| {
            segment.map_or(Resolved::Absent, |n| {
                follow(outside_of(&n.layers, n.layers.len() - 1), name, setup)
            })
        };
        // Each word as setup.sh receives it, with whether the shell would still expand
        // something in it and whether an expansion in it is unquoted, so the word may
        // split into more (an unreadable one may then hold words beyond the one it stands
        // for; `"$PREFIX"$FLAGS` splits at `$FLAGS` however `$PREFIX` is quoted).
        let mut words: Vec<(String, bool, bool)> = Vec::new();
        for (w, literal) in segment.map(|n| n.args.as_slice()).unwrap_or_default() {
            // A field of the expanded program word is already what setup.sh receives.
            if *literal {
                words.push((w.clone(), false, false));
                continue;
            }
            let quoted = marked(w, |c| c == DQUOTED);
            // An explicit empty quote beside the reference (`$X''`) is a word of its own.
            let explicit_empty = marked(w, |c| c == BOUNDARY);
            match reference(w).map(shell_env) {
                // A double-quoted expansion is one word, whatever it holds.
                Some(Resolved::Plain(v)) if quoted => {
                    words.push((v.to_string(), false, false));
                }
                Some(Resolved::Plain(v)) => {
                    let before = words.len();
                    words.extend(fields(v).map(|w| (w.to_string(), false, false)));
                    // A value with no field beside an explicit empty quote is still a word.
                    if words.len() == before && explicit_empty {
                        words.push((String::new(), false, false));
                    }
                }
                // An unset variable expands to nothing: no word unquoted, one empty word
                // in double quotes or beside an explicit empty quote, as bash passes it.
                Some(Resolved::Absent) => {
                    if quoted || explicit_empty {
                        words.push((String::new(), false, false));
                    }
                }
                // A word mixing text with one readable reference splits as the shell does.
                _ => {
                    if let Some(n) = segment
                        && let Some(ws) =
                            expand_mixed_word(w, outside_of(&n.layers, n.layers.len() - 1), setup)
                    {
                        words.extend(ws.into_iter().map(|x| (x, false, false)));
                    } else {
                        words.push((
                            unescape(&without_unknown(w)),
                            expands(w),
                            expands_unquoted(w),
                        ));
                    }
                }
            }
        }
        let plain = |name: &str| match source(name) {
            Resolved::Plain(v) => Some(v),
            _ => None,
        };
        let mut c = SetupCommand {
            switches: Vec::new(),
            core_values: None,
            metallb_config: None,
            core_values_expands: false,
            metallb_config_expands: false,
            site_overlay: None,
            env_skip_dpf: plain("NICO_SKIP_DPF") == Some("true")
                || plain("NICO_INSTALL_DPF") == Some("false"),
            env_skip_rms: plain("NICO_SKIP_RMS") == Some("true")
                || plain("NICO_INSTALL_RMS") == Some("false"),
            env_skip_vault: plain("NICO_SKIP_VAULT") == Some("true")
                || plain("NICO_INSTALL_VAULT") == Some("false"),
            env_observability: plain("WITH_OBSERVABILITY") == Some("true"),
            env_contour: plain("NICO_INSTALL_CONTOUR") == Some("true"),
            parse_error,
            env_error: None,
            switch_error: None,
            unexpanded: Vec::new(),
            unknown_invocation,
            script: segment.map(|n| n.script.clone()),
            runs_setup_sh,
            changes_dir,
            layers: segment.map(|n| n.layers.clone()).unwrap_or_default(),
        };
        let mut i = 0;
        while i < words.len() {
            let (w, unexpanded, _) = words[i].clone();
            let w = w.as_str();
            let operand = words.get(i + 1).cloned();
            let value = operand.as_ref().map(|(v, _, _)| v.clone());
            let takes_value = value.is_some();
            // An operand this tool cannot read, with an unquoted expansion in it, may hold
            // more words than the one it stands for (`$VALUES` = `values/x.yaml
            // --skip-dpf`): what else it adds is unknown, as for any unreadable word.
            let operand_expands = operand.as_ref().is_some_and(|(_, e, _)| *e);
            // setup.sh exits 1 on a switch that takes a value and gets none.
            if !takes_value
                && matches!(
                    w,
                    "--core-values" | "--metallb-config" | "--site-overlay" | "--flow-values"
                )
            {
                c.switch_error
                    .get_or_insert_with(|| format!("setup.sh needs an operand after `{w}`"));
            }
            if operand.as_ref().is_some_and(|(_, e, splits)| *e && *splits)
                && matches!(
                    w,
                    "--core-values" | "--metallb-config" | "--site-overlay" | "--flow-values"
                )
                && let Some(v) = &value
            {
                c.unexpanded.push(v.clone());
            }
            match w {
                "--core-values" => {
                    c.core_values = value;
                    c.core_values_expands = operand_expands;
                    i += usize::from(takes_value);
                }
                "--metallb-config" => {
                    c.metallb_config = value;
                    c.metallb_config_expands = operand_expands;
                    i += usize::from(takes_value);
                }
                "--site-overlay" => {
                    c.site_overlay = value;
                    i += usize::from(takes_value);
                }
                "--flow-values" => i += usize::from(takes_value),
                "-y"
                | "--ignore-preflight-errors"
                | "--skip-core"
                | "--skip-rest"
                | "--install-dpf"
                | "--skip-dpf"
                | "--install-rms"
                | "--skip-rms"
                | "--install-vault"
                | "--skip-vault"
                | "--with-observability"
                | "--install-contour"
                | "--debug" => c.switches.push(w.to_string()),
                // An expression the shell would expand that the expansion above could not
                // read: what it adds is unknown, so it is reported, not refused.
                _ if unexpanded => c.unexpanded.push(w.to_string()),
                // setup.sh's usage arm exits 1 on any other word, a misspelled switch
                // included.
                _ => {
                    c.switch_error
                        .get_or_insert_with(|| format!("setup.sh does not accept `{w}`"));
                }
            }
            i += 1;
        }
        // setup.sh starts from NICO_INSTALL_*, lets NICO_SKIP_*=true and then the switches
        // override it, and exits unless the result is exactly `true` or `false`. Checked
        // against the switches as parsed, since a word an option consumed as its value
        // (`--core-values --skip-rms`) decides nothing.
        let invalid_install = |install: &str, skip: &str, skip_sw: &str, install_sw: &str| {
            let overridden = plain(skip) == Some("true") || c.has(skip_sw) || c.has(install_sw);
            match plain(install) {
                // `${NICO_INSTALL_DPF:-true}`: setup.sh takes an empty value as unset.
                Some(v) if !v.is_empty() && !overridden && v != "true" && v != "false" => {
                    Some(format!("{install} must be true or false (got '{v}')"))
                }
                _ => None,
            }
        };
        if runs_setup_sh {
            // Every component control setup.sh reads: the install variable it validates,
            // the skip variable and the two switches that override both.
            const CONTROLS: [(&str, &str, &str, &str); 3] = [
                (
                    "NICO_INSTALL_DPF",
                    "NICO_SKIP_DPF",
                    "--skip-dpf",
                    "--install-dpf",
                ),
                (
                    "NICO_INSTALL_RMS",
                    "NICO_SKIP_RMS",
                    "--skip-rms",
                    "--install-rms",
                ),
                (
                    "NICO_INSTALL_VAULT",
                    "NICO_SKIP_VAULT",
                    "--skip-vault",
                    "--install-vault",
                ),
            ];
            const FLAGS: [(&str, &str); 2] = [
                ("WITH_OBSERVABILITY", "--with-observability"),
                ("NICO_INSTALL_CONTOUR", "--install-contour"),
            ];
            // A secret-sourced control is unreadable here, unless a switch, or the other
            // control of the pair with a plain value (`NICO_SKIP_*=true` for the install
            // variable, `NICO_INSTALL_*=false` for the skip variable), settles the
            // component whatever the secret holds.
            let secret = |name: &str, switches: &[&str], settles: Option<(&str, &str)>| {
                let decided = switches.iter().any(|s| c.has(s))
                    || settles.is_some_and(|(var, value)| plain(var) == Some(value));
                let unreadable = match source(name) {
                    Resolved::Secret => "comes from a secret source the gate cannot read",
                    Resolved::Expression => "is a shell expression the gate cannot read",
                    Resolved::Plain(_) | Resolved::Absent => return None,
                };
                (!decided).then(|| {
                    format!(
                        "{name} {unreadable}; set a plain value or decide it with {}",
                        switches.join("/")
                    )
                })
            };
            c.env_error = CONTROLS
                .iter()
                .find_map(|(install, skip, skip_sw, install_sw)| {
                    secret(install, &[skip_sw, install_sw], Some((skip, "true")))
                        .or_else(|| secret(skip, &[skip_sw, install_sw], Some((install, "false"))))
                        .or_else(|| invalid_install(install, skip, skip_sw, install_sw))
                })
                .or_else(|| {
                    FLAGS
                        .iter()
                        .find_map(|(name, sw)| secret(name, &[sw], None))
                });
        }
        c
    }

    pub(crate) fn has(&self, switch: &str) -> bool {
        self.switches.iter().any(|s| s == switch)
    }

    /// False when no simple command on the line runs `setup.sh`; the component
    /// readers then describe setup.sh's defaults, not a decision the provider made.
    pub(crate) fn runs_setup_sh(&self) -> bool {
        self.runs_setup_sh
    }

    /// Whether a `cd` anywhere on the line, inner shells included, moves where a relative
    /// operand is read from.
    pub(crate) fn changes_dir(&self) -> bool {
        self.changes_dir
    }

    /// A variable as `setup.sh` sees it: through the assignments and `env` controls around
    /// the invocation, then `setup.env`.
    pub(crate) fn variable<'a>(&'a self, name: &str, setup: &'a Setup) -> Resolved<'a> {
        follow(&self.layers, name, setup)
    }
}

/// The layers of the shells outside the one that expands layer `at`.
fn outside_of(layers: &[Layer], at: usize) -> &[Layer] {
    let shell = layers[at].shell;
    let first = layers.iter().position(|l| l.shell == shell).unwrap_or(0);
    &layers[..first]
}

/// A variable as `setup.sh` sees it through `layers`, with a reference assigned on the
/// command line followed where the shell expands it.
fn follow<'a>(layers: &'a [Layer], name: &str, setup: &'a Setup) -> Resolved<'a> {
    match Layer::resolve_at(layers, name, setup) {
        (Resolved::Plain(_), Some(at)) if at.expands => {
            split_if(at, follow_reference(layers, at, setup, 0))
        }
        (r, _) => r,
    }
}

/// bash splits an unquoted expansion in an `env` argument into fields; the first is the
/// value (`env A=$X cmd` with `X="true "` passes `A=true`).
fn split_if<'a>(found: Found<'a>, resolved: Resolved<'a>) -> Resolved<'a> {
    match resolved {
        Resolved::Plain(v) if found.split => {
            // `NAME=` and the value are one word only while the value starts with no
            // blank: ` true` splits into `NAME=` and `true`, a program word for `env`.
            if v.starts_with([' ', '\t', '\n']) {
                // Blanks alone leave `NAME=` with an empty value and no further word.
                return if fields(v).next().is_none() {
                    Resolved::Plain("")
                } else {
                    Resolved::Expression
                };
            }
            let mut parts = fields(v);
            let first = parts.next().unwrap_or("");
            // A second field is another word for `env`, the program it runs: the line
            // then does not run what it appears to, which this reading cannot follow.
            if parts.next().is_some() {
                Resolved::Expression
            } else {
                Resolved::Plain(first)
            }
        }
        r => r,
    }
}

/// A value assigned at `at` that the shell expands, followed where it expands it.
/// `NAME="${OTHER}"` on the command line is expanded by the shell before the command,
/// every `env` of that shell included, runs: a bare reference is followed in the
/// environment the shell itself had (the earlier assignments of the same command, then
/// the layers of the shells outside, then `setup.env`), which is also where a
/// self-reference (`TAG="$TAG"`) takes the inherited value from; an assignment found there
/// that is itself a reference is followed from its own place in turn. Any other expression
/// is unreadable here. A `setup.env` value is a literal and is never expanded, and so is a
/// quoted or escaped `$` (`'$X'`, `\$X`): the shell passes it as text, and the comparison
/// that reads it sees that text.
fn follow_reference<'a>(
    layers: &'a [Layer],
    at: Found<'a>,
    setup: &'a Setup,
    depth: usize,
) -> Resolved<'a> {
    // Each step moves backward or outward, so a chain ends; the bound guards the reading
    // all the same.
    let Some(other) = at.bare.filter(|_| depth < 32) else {
        return Resolved::Expression;
    };
    // An earlier assignment of the same command applies first
    // (`TAG=inner NICO_CORE_IMAGE_TAG=$TAG ./setup.sh`).
    let earlier = at.pre.and_then(|j| {
        layers[at.layer].pre[..j]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, a)| a.name == other)
    });
    match earlier {
        Some((j, a)) if a.expands => follow_reference(
            layers,
            Found {
                layer: at.layer,
                pre: Some(j),
                expands: true,
                bare: a.reference.as_deref(),
                split: false,
            },
            setup,
            depth + 1,
        ),
        Some((_, a)) => Resolved::Plain(&a.value),
        None => {
            let outer = outside_of(layers, at.layer);
            match Layer::resolve_at(outer, other, setup) {
                (Resolved::Plain(_), Some(f)) if f.expands => {
                    split_if(f, follow_reference(outer, f, setup, depth + 1))
                }
                (r, _) => r,
            }
        }
    }
}

impl SetupCommand {
    /// `setup.sh` installs DPF and RMS unless a switch or a variable says otherwise.
    /// The last of two opposing switches wins, as `setup.sh` applies them in argument
    /// order; the variables decide only when neither switch is given.
    fn last_of(&self, skip: &str, install: &str, env_skips: bool) -> bool {
        match self
            .switches
            .iter()
            .rev()
            .find(|s| s.as_str() == skip || s.as_str() == install)
        {
            Some(s) => s == install,
            None => !env_skips,
        }
    }
    pub(crate) fn installs_dpf(&self) -> bool {
        self.last_of("--skip-dpf", "--install-dpf", self.env_skip_dpf)
    }
    /// DPF runs the DPU cluster on Kamaji unless `setup.sh` is given an existing cluster.
    pub(crate) fn installs_dpf_on_kamaji(&self, setup: &Setup) -> bool {
        self.installs_dpf()
            && matches!(
                self.variable("NICO_DPF_EXISTING_CLUSTER_KUBECONFIG", setup),
                Resolved::Absent | Resolved::Plain("")
            )
    }
    pub(crate) fn installs_rms(&self) -> bool {
        self.last_of("--skip-rms", "--install-rms", self.env_skip_rms)
    }
    pub(crate) fn installs_vault(&self) -> bool {
        self.last_of("--skip-vault", "--install-vault", self.env_skip_vault)
    }
    pub(crate) fn with_observability(&self) -> bool {
        self.has("--with-observability") || self.env_observability
    }
    pub(crate) fn installs_contour(&self) -> bool {
        self.has("--install-contour") || self.env_contour
    }
    pub(crate) fn installs_rest(&self) -> bool {
        !self.has("--skip-rest")
    }
    pub(crate) fn installs_core(&self) -> bool {
        !self.has("--skip-core")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(line: &str) -> SetupCommand {
        let setup = Setup {
            command: line.to_string(),
            env: Default::default(),
        };
        SetupCommand::parse(&setup)
    }

    #[test]
    fn quoted_switches_and_paths_parse_as_the_shell_would() {
        let c = cmd(r#"./setup.sh "--skip-dpf" --core-values 'values/my site.yaml' --skip-rms"#);
        assert!(!c.installs_dpf(), "a quoted switch is still the switch");
        assert!(!c.installs_rms());
        assert_eq!(c.core_values.as_deref(), Some("values/my site.yaml"));
        assert!(c.parse_error.is_none());
        let c = cmd(r#"./setup.sh --metallb-config values/a\ b.yaml"#);
        assert_eq!(c.metallb_config.as_deref(), Some("values/a b.yaml"));
    }

    #[test]
    fn comments_and_continuations_read_as_the_shell_reads_them() {
        let c = cmd("./setup.sh --skip-rms # --skip-dpf");
        assert!(c.installs_dpf(), "a commented-out switch is not a switch");
        assert!(!c.installs_rms());
        let c =
            cmd("./setup.sh \\\n  --with-observability \\\n  --core-values values/nico-core.yaml");
        assert!(c.with_observability(), "a continuation joins the lines");
        assert_eq!(c.core_values.as_deref(), Some("values/nico-core.yaml"));
        let c = cmd(r##"./setup.sh --site-overlay "over#lay""##);
        assert_eq!(
            c.site_overlay.as_deref(),
            Some("over#lay"),
            "a quoted # is text"
        );
    }

    #[test]
    fn a_leading_comment_and_leading_assignments_are_read() {
        let c = cmd("# deployment options\n./setup.sh --skip-dpf --skip-rms");
        assert!(
            !c.installs_dpf(),
            "the command after a comment line still counts"
        );
        assert!(!c.installs_rms());
        let c = cmd("NICO_SKIP_DPF=true WITH_OBSERVABILITY=true ./setup.sh --skip-rms");
        assert!(
            !c.installs_dpf(),
            "a leading assignment is setup.sh's environment"
        );
        assert!(c.with_observability());
        assert!(!c.switches.iter().any(|w| w.contains('=')));
    }

    #[test]
    fn switches_after_a_shell_operator_belong_to_another_command() {
        let c = cmd("./setup.sh --skip-rms && echo --skip-dpf");
        assert!(c.installs_dpf(), "--skip-dpf is echo's argument");
        assert!(!c.installs_rms());
        let c = cmd("./setup.sh ; ./other.sh --skip-dpf");
        assert!(c.installs_dpf());
        let c = cmd("./setup.sh --skip-rms; echo --skip-dpf");
        assert!(c.installs_dpf(), "an attached `;` still ends the command");
        assert!(!c.installs_rms());
    }

    #[test]
    fn an_unescaped_newline_ends_the_command() {
        let c = cmd("./setup.sh --skip-rms\necho --skip-dpf");
        assert!(
            c.installs_dpf(),
            "--skip-dpf belongs to echo on the next line"
        );
        assert!(!c.installs_rms());
        let c = cmd("./setup.sh --skip-rms # note\necho --skip-dpf");
        assert!(c.installs_dpf(), "a comment does not join the lines");
        let c = cmd("# options\n\n./setup.sh --skip-dpf\n");
        assert!(
            !c.installs_dpf(),
            "leading comments and blank lines are skipped"
        );
    }

    #[test]
    fn an_env_prefix_and_an_operator_after_a_value_switch_are_read_as_the_shell_does() {
        let c = cmd("env NICO_SKIP_DPF=true ./setup.sh --skip-rms");
        assert!(
            !c.installs_dpf(),
            "`env NAME=value` sets setup.sh's environment"
        );
        let c = cmd("./setup.sh --flow-values ; echo --skip-dpf");
        assert!(
            c.installs_dpf(),
            "an operator is not a switch's value and ends the command"
        );
        assert!(c.core_values.is_none());
    }

    #[test]
    fn redirections_are_not_command_separators() {
        let c = cmd("./setup.sh 2>&1 --skip-rms");
        assert!(
            !c.installs_rms(),
            "2>&1 is a redirection inside the command"
        );
        let c = cmd("./setup.sh &> setup.log --skip-dpf");
        assert!(!c.installs_dpf(), "&> is a redirection too");
        let c = cmd("./setup.sh --skip-rms >out.txt & echo --skip-dpf");
        assert!(c.installs_dpf(), "a bare & still ends the command");
    }

    /// `-c` inside an option cluster, or after other options, runs the string too.
    #[test]
    fn dash_c_in_an_option_cluster_runs_the_string() {
        for line in [
            "bash -lc './setup.sh --skip-dpf --skip-rms'",
            "bash -l -c './setup.sh --skip-dpf --skip-rms'",
            "bash -xe -c './setup.sh --skip-dpf --skip-rms' bash --install-rms",
        ] {
            let c = cmd(line);
            assert!(
                !c.installs_rms() && !c.installs_dpf() && c.parse_error.is_none(),
                "{line}"
            );
        }
        let c = cmd("bash -nc './setup.sh --skip-dpf'; ./setup.sh --skip-rms");
        assert!(c.installs_dpf() && !c.installs_rms(), "`-n` runs nothing");
        let c = cmd("bash -c -n ./setup.sh --skip-rms; ./setup.sh --skip-dpf");
        assert!(
            !c.installs_dpf() && c.installs_rms(),
            "unquoted `-n` command"
        );
        let c = cmd("cd helm-prereqs && bash -n ./setup.sh --skip-rms");
        assert!(!c.runs_setup_sh(), "`-n` alone runs nothing");
        let c = cmd("bash -n +n ./setup.sh --skip-rms");
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "`+n` turns noexec off"
        );
    }

    #[test]
    fn switches_come_from_the_simple_command_that_runs_setup_sh() {
        let c = cmd("cd helm-prereqs && ./setup.sh --skip-rms --skip-dpf");
        assert!(c.runs_setup_sh());
        assert!(!c.installs_rms() && !c.installs_dpf(), "after `cd … &&`");
        let c =
            cmd("cd helm-prereqs && NICO_SKIP_RMS=true bash -x ./setup.sh --core-values v.yaml");
        assert!(!c.installs_rms(), "an assignment before the interpreter");
        assert_eq!(c.core_values.as_deref(), Some("v.yaml"));
        let c = cmd("test -x ./setup.sh && ./setup.sh --skip-rms");
        assert!(
            !c.installs_rms(),
            "a guard naming the script is not the command that runs it"
        );
        let c = cmd("test -x /a/setup.sh && /b/setup.sh -y");
        assert_eq!(
            c.script.as_deref(),
            Some("/b/setup.sh"),
            "the script word is the invocation's, not the guard's"
        );
        let c = cmd("(cd helm-prereqs && ./setup.sh --skip-rms)");
        assert!(
            !c.installs_rms(),
            "a closing parenthesis is not part of the switch"
        );
        let c = cmd("bash -c './setup.sh --skip-dpf --skip-rms'");
        assert!(
            c.runs_setup_sh() && !c.installs_dpf() && !c.installs_rms(),
            "`bash -c` runs the string"
        );
        let c = cmd("echo '(' ./setup.sh --skip-rms && ./setup.sh --skip-dpf");
        assert!(
            c.installs_rms() && !c.installs_dpf(),
            "a quoted parenthesis is a word, not a boundary"
        );
        let c = cmd("./setup.sh --core-values ')' --skip-rms");
        assert_eq!(
            c.core_values.as_deref(),
            Some(")"),
            "a quoted parenthesis is an argument"
        );
        assert!(!c.installs_rms());
        let c = cmd("echo ';' ./setup.sh --skip-rms; ./setup.sh --skip-dpf");
        assert!(
            c.installs_rms() && !c.installs_dpf(),
            "a quoted semicolon likewise"
        );
        let c = cmd("env NICO_SKIP_RMS=true bash -c 'env -u NICO_SKIP_RMS ./setup.sh --skip-dpf'");
        assert!(
            c.installs_rms() && !c.installs_dpf(),
            "the outer `env` line is resolved before the inner `env -u`"
        );
        let c = cmd("NICO_SKIP_RMS=true bash -c 'env -u NICO_SKIP_RMS ./setup.sh --skip-dpf'");
        assert!(
            c.installs_rms() && !c.installs_dpf(),
            "an inner `env -u` removes an inherited assignment"
        );
        let c = cmd("./setup.sh --core-values $(printf '%s' 'site(.yaml') --skip-rms");
        assert_eq!(
            c.core_values.as_deref(),
            Some("$(printf '%s' 'site(.yaml')"),
            "quotes inside a substitution"
        );
        assert!(!c.installs_rms() && c.parse_error.is_none());
        let c = cmd(r#"./setup.sh --core-values "$(printf '%s' "site;values.yaml")" --skip-rms"#);
        assert_eq!(
            c.core_values.as_deref(),
            Some(r#"$(printf '%s' "site;values.yaml")"#)
        );
        assert!(
            !c.installs_rms(),
            "a substitution inside quotes keeps its own quotes"
        );
        let c = cmd("./setup.sh --skip-rms <<< 'yes'");
        assert!(
            !c.installs_rms() && c.parse_error.is_none(),
            "a here-string is a plain redirection"
        );
        let c = cmd(
            "./setup.sh --core-values \"$(printf values.yaml # user's directory\n)\" --skip-rms",
        );
        assert!(
            c.core_values.is_some() && !c.installs_rms() && c.parse_error.is_none(),
            "a comment inside a substitution is skipped: {:?}",
            c.parse_error
        );
        let c = cmd("cat <<EOF\n./setup.sh --skip-dpf\nEOF\n./setup.sh --skip-rms");
        assert!(
            c.parse_error
                .as_deref()
                .is_some_and(|e| e.contains("here-document")),
            "a here-document is refused rather than read as commands: {:?}",
            c.parse_error
        );
        let c = cmd("./setup.sh --skip-rms >|setup.log");
        assert!(
            !c.installs_rms() && c.parse_error.is_none(),
            "`>|` is one redirection"
        );
        let c = cmd(r#"TAG=$(echo "$(echo "(")") ./setup.sh --skip-rms"#);
        assert!(
            !c.installs_rms() && c.parse_error.is_none(),
            "nested substitutions in quotes"
        );
        let c = cmd("./setup.sh > >(tee setup.log) --skip-rms");
        assert!(
            !c.installs_rms() && c.parse_error.is_none(),
            "a process substitution is one target"
        );
        let c = cmd("NICO_SKIP_RMS=true bash -c 'cd helm-prereqs && ./setup.sh --skip-dpf'");
        assert!(
            !c.installs_rms() && !c.installs_dpf(),
            "the outer assignment reaches every embedded command"
        );
        let c = cmd(
            r"printf '%s\n' bash -c 'echo preview; ./setup.sh --skip-rms' && ./setup.sh --skip-dpf",
        );
        assert!(
            c.installs_rms() && !c.installs_dpf(),
            "`bash` as an argument is not expanded"
        );
        let c = cmd("./setup.sh --core-values $(pwd)/values.yaml --skip-rms");
        assert_eq!(
            c.core_values.as_deref(),
            Some("$(pwd)/values.yaml"),
            "a substitution stays in its word"
        );
        assert!(!c.installs_rms());
        let c = cmd("bash -c './setup.sh --skip-rms' bash --skip-dpf");
        assert!(
            c.installs_dpf(),
            "words after the `-c` string are positional parameters"
        );
        let c = cmd("env test -x ./setup.sh && ./setup.sh --skip-rms");
        assert!(!c.installs_rms(), "a wrapped guard is still a guard");
        let c = cmd("./setup.sh --skip-rms --core-values v.yaml && rm ./setup.sh");
        assert!(
            !c.installs_rms(),
            "a trailing reference does not replace the invocation"
        );
        assert_eq!(c.core_values.as_deref(), Some("v.yaml"));
        let c = cmd("caffeinate ./setup.sh --skip-rms");
        assert!(
            !c.installs_rms(),
            "an unlisted wrapper still reads the switches"
        );
        let c = cmd("timeout -k 10 300 ./setup.sh --skip-rms; ./setup.sh --skip-dpf");
        assert!(
            !c.installs_rms() && c.installs_dpf(),
            "a wrapper's operands do not hide the script"
        );
        let c = cmd("env NICO_SCRIPT=/opt/helpers/setup.sh NICO_SKIP_RMS=true ./setup.sh");
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "an assignment naming the script is not it"
        );
        let c = cmd("env -u BASH_ENV ./setup.sh --skip-dpf");
        assert!(!c.installs_dpf(), "`env` options do not hide the script");
        let c = cmd("bash -euo pipefail ./setup.sh --skip-dpf");
        assert!(
            !c.installs_dpf(),
            "combined interpreter options do not hide it either"
        );
        let c = cmd("sudo -E nohup ./setup.sh --skip-rms");
        assert!(!c.installs_rms(), "nor do wrappers");
        let c = cmd("NICO_SKIP_RMS=true env ./setup.sh --skip-dpf");
        assert!(
            c.runs_setup_sh(),
            "`env` after an assignment still runs setup.sh"
        );
        assert!(!c.installs_rms() && !c.installs_dpf());
        let c = cmd("bash -o pipefail ./setup.sh --skip-dpf");
        assert!(
            !c.installs_dpf(),
            "`-o pipefail` is one option, the script follows"
        );
        let c = cmd("sh -- ./setup.sh --skip-rms");
        assert!(!c.installs_rms(), "`--` ends the interpreter's options");
        let c = cmd("python3 tools/deploy-site.py --site dc1");
        assert!(!c.runs_setup_sh(), "another deployer decides nothing");
        assert!(c.switches.is_empty(), "{:?}", c.switches);
        let c = cmd("./setup.sh --skip-rms && echo --skip-dpf");
        assert!(
            !c.installs_rms() && c.installs_dpf(),
            "the next command's words are not switches"
        );
    }

    #[test]
    fn redirection_operators_and_their_targets_are_not_arguments() {
        let c = cmd("./setup.sh --skip-rms>setup.log");
        assert!(!c.installs_rms(), "the switch ends at the redirection");
        let c = cmd("./setup.sh --skip-rms > --skip-dpf");
        assert!(c.installs_dpf(), "the redirection target is not a switch");
        let c = cmd("./setup.sh >> 'set up.log' 2>&1 --core-values v.yaml");
        assert_eq!(c.core_values.as_deref(), Some("v.yaml"));
        let c = cmd("./setup.sh --skip-dpf 2>/dev/null");
        assert!(
            !c.installs_dpf(),
            "a descriptor number is part of the redirection"
        );
        let c = cmd(r#"./setup.sh --core-values "2">/dev/null --skip-rms"#);
        assert_eq!(
            c.core_values.as_deref(),
            Some("2"),
            "a quoted digit is an argument"
        );
        assert!(!c.installs_rms());
        let (_, err) = shell_words("./setup.sh --skip-rms >");
        assert_eq!(err.as_deref(), Some("redirection without a target"));
        for line in [
            "./setup.sh --skip-rms >\necho x",
            "./setup.sh > # comment\necho x",
        ] {
            let (tokens, err) = shell_words(line);
            assert!(
                err.is_some(),
                "a newline does not supply a target: {line:?}"
            );
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(t, Token::Word(w) if w == "echo")),
                "the next line's command is not the target: {tokens:?}"
            );
        }
        let (tokens, err) = shell_words("./setup.sh > ; echo x");
        assert!(
            err.is_some(),
            "a dangling redirection before an operator is an error too"
        );
        let words: Vec<&str> = tokens.iter().filter_map(Token::text).collect();
        assert_eq!(
            words,
            ["./setup.sh", ";", "echo", "x"],
            "an operator ends a dangling redirection"
        );
    }

    fn with(command: &str, env: &[(&str, EnvValue)]) -> SetupCommand {
        SetupCommand::parse(&Setup {
            command: command.to_string(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        })
    }

    fn secret() -> EnvValue {
        EnvValue::Secret(crate::sitedef::SecretSource {
            from: "env".to_string(),
            path: None,
            name: Some("SITE_SKIP_RMS".to_string()),
        })
    }

    #[test]
    fn each_env_wrapper_is_its_own_layer() {
        let c = cmd("env NICO_SKIP_RMS=true env -u NICO_SKIP_RMS ./setup.sh");
        assert!(
            c.installs_rms(),
            "the inner removal wins over the outer assignment"
        );
    }

    #[test]
    fn a_secret_sourced_control_needs_a_plain_value_or_a_decision() {
        let c = with("./setup.sh", &[("NICO_SKIP_RMS", secret())]);
        assert!(
            c.env_error
                .as_deref()
                .is_some_and(|e| e.contains("NICO_SKIP_RMS") && e.contains("secret")),
            "{:?}",
            c.env_error
        );
        let c = with("./setup.sh --skip-rms", &[("NICO_SKIP_RMS", secret())]);
        assert!(
            c.env_error.is_none() && !c.installs_rms(),
            "a switch decides over the secret"
        );
        let c = with(
            "./setup.sh --core-values --skip-rms",
            &[("NICO_SKIP_RMS", secret())],
        );
        assert!(
            c.env_error.is_some(),
            "a word consumed as an option's value decides nothing"
        );
        let c = with(
            "./setup.sh",
            &[
                ("NICO_INSTALL_DPF", secret()),
                ("NICO_SKIP_DPF", EnvValue::Plain("true".into())),
            ],
        );
        assert!(
            c.env_error.is_none() && !c.installs_dpf(),
            "a plain skip decides before setup.sh reads the install variable"
        );
        let c = with("./setup.sh", &[("WITH_OBSERVABILITY", secret())]);
        assert!(
            c.env_error.is_some(),
            "the observability flag is a control too"
        );
    }

    /// `./setup.sh $FLAGS`: the shell expands the reference before setup.sh reads it.
    #[test]
    fn a_reference_after_setup_sh_is_expanded_or_reported() {
        let c = with(
            "./setup.sh $FLAGS",
            &[("FLAGS", EnvValue::Plain("--skip-rms --skip-dpf".into()))],
        );
        assert!(
            !c.installs_rms() && !c.installs_dpf() && c.switch_error.is_none(),
            "a plain value is split into the switches it holds"
        );
        let c = with(
            "env FLAGS=--skip-dpf ./setup.sh $FLAGS --skip-rms",
            &[("FLAGS", EnvValue::Plain("--install-dpf".into()))],
        );
        assert!(
            c.installs_dpf() && !c.installs_rms(),
            "the shell expands the argument before `env` sets FLAGS for setup.sh"
        );
        let c = with(
            "env FLAGS=--install-dpf bash -c './setup.sh $FLAGS --skip-rms'",
            &[("FLAGS", EnvValue::Plain("--skip-dpf".into()))],
        );
        assert!(
            c.installs_dpf() && !c.installs_rms(),
            "the inner shell expands the argument in the environment it inherited"
        );
        let c = with(
            "./setup.sh --core-values $EMPTY values/nico-core.yaml --skip-rms",
            &[("EMPTY", EnvValue::Plain(String::new()))],
        );
        assert_eq!(
            c.core_values.as_deref(),
            Some("values/nico-core.yaml"),
            "an empty expansion vanishes before the option takes its operand"
        );
        assert!(!c.installs_rms() && c.switch_error.is_none());
        let c = with("./setup.sh $FLAGS --skip-rms", &[("FLAGS", secret())]);
        assert!(
            c.switch_error.is_none() && !c.installs_rms(),
            "an unreadable value is not an unknown switch"
        );
        assert_eq!(c.unexpanded, vec!["$FLAGS".to_string()]);
        let c = cmd("./setup.sh $(cat flags)");
        assert_eq!(c.unexpanded, vec!["$(cat flags)".to_string()]);
    }

    #[test]
    fn a_plain_install_false_settles_a_secret_skip() {
        let c = with(
            "./setup.sh",
            &[
                ("NICO_SKIP_DPF", secret()),
                ("NICO_INSTALL_DPF", EnvValue::Plain("false".into())),
            ],
        );
        assert!(
            c.env_error.is_none() && !c.installs_dpf(),
            "the component is skipped whatever the secret holds"
        );
    }

    #[test]
    fn a_double_dash_ends_the_interpreter_options_before_the_string() {
        let c = cmd("bash -c -- './setup.sh --skip-rms'");
        assert!(c.runs_setup_sh() && !c.installs_rms());
    }

    #[test]
    fn a_read_write_redirection_is_not_a_here_document() {
        let c = cmd("./setup.sh --skip-rms <>/dev/null");
        assert!(!c.installs_rms() && c.parse_error.is_none());
    }

    #[test]
    fn the_vault_install_variable_is_validated_like_the_others() {
        let c = with(
            "./setup.sh",
            &[("NICO_INSTALL_VAULT", EnvValue::Plain("yes".into()))],
        );
        assert_eq!(
            c.env_error.as_deref(),
            Some("NICO_INSTALL_VAULT must be true or false (got 'yes')")
        );
    }

    #[test]
    fn a_word_setup_sh_does_not_accept_is_refused() {
        let c = cmd("./setup.sh --skip-rsm --skip-dpf");
        assert_eq!(
            c.switch_error.as_deref(),
            Some("setup.sh does not accept `--skip-rsm`")
        );
        assert!(!c.installs_dpf(), "the known switch still counts");
        let c = cmd("./setup.sh --core-values values/a.yaml extra");
        assert!(
            c.switch_error.is_some(),
            "a stray word is refused like setup.sh does"
        );
    }

    #[test]
    fn backticks_are_one_word_and_an_unterminated_one_is_an_error() {
        let c = cmd("./setup.sh --core-values `echo v;x` --skip-rms");
        assert_eq!(
            c.core_values.as_deref(),
            Some("`echo v;x`"),
            "a `;` inside backticks does not split the command"
        );
        assert!(!c.installs_rms() && c.parse_error.is_none());
        let c = cmd("TAG=`echo '#'` ./setup.sh --skip-rms");
        assert!(
            !c.installs_rms() && c.parse_error.is_none(),
            "a `#` inside backticks is text"
        );
        let c = cmd("./setup.sh --core-values \"`echo a`.yaml\" --skip-rms");
        assert_eq!(c.core_values.as_deref(), Some("`echo a`.yaml"));
        let c = cmd("./setup.sh `echo --skip-rms");
        assert!(
            c.parse_error
                .as_deref()
                .is_some_and(|e| e.contains("backtick"))
        );
    }

    /// A reference assigned on the command line is expanded where it stands: through the
    /// layers around it, then `setup.env`; a self-reference passes the inherited value on.
    #[test]
    fn a_reference_on_the_command_line_is_expanded_where_it_stands() {
        let setup = |command: &str, env: &[(&str, &str)]| Setup {
            command: command.to_string(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), EnvValue::Plain(v.to_string())))
                .collect(),
        };
        let s = setup(
            "env TAG=v2 bash -c 'NICO_CORE_IMAGE_TAG=$TAG ./setup.sh --skip-dpf --skip-rms'",
            &[("TAG", "v1"), ("NICO_CORE_IMAGE_TAG", "v0")],
        );
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Plain("v2")
            ),
            "the outer `env` layer is the environment the reference expands in"
        );
        let s = setup(
            "NICO_CORE_IMAGE_TAG=\"${NICO_CORE_IMAGE_TAG}\" ./setup.sh",
            &[("NICO_CORE_IMAGE_TAG", "v1")],
        );
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Plain("v1")
            ),
            "a self-reference passes the inherited value through"
        );
        let s = setup("NICO_CORE_IMAGE_TAG=$(date) ./setup.sh", &[]);
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Expression
            ),
            "any other expression is unreadable here"
        );
        let s = setup(
            "NICO_CORE_IMAGE_TAG=$TAG env TAG=v2 ./setup.sh",
            &[("TAG", "v1")],
        );
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Plain("v1")
            ),
            "the shell expands the assignment before `env` sets TAG"
        );
        let s = setup(
            "NICO_CORE_IMAGE_TAG=\"$NICO_CORE_IMAGE_TAG\" env ./setup.sh",
            &[("NICO_CORE_IMAGE_TAG", "v1")],
        );
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Plain("v1")
            ),
            "a self-reference through a bare `env` still reads the inherited value"
        );
        let s = setup(
            "env TAG=v2 env NICO_CORE_IMAGE_TAG=$TAG ./setup.sh",
            &[("TAG", "v1")],
        );
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Plain("v1")
            ),
            "the shell expands every assignment before either `env` runs"
        );
        let s = setup(
            "TAG=inner NICO_CORE_IMAGE_TAG=$TAG ./setup.sh",
            &[("TAG", "outer")],
        );
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Plain("inner")
            ),
            "an earlier assignment of the same command applies first"
        );
        let s = setup(
            "NICO_SKIP_DPF=$SKIP ./setup.sh --skip-rms",
            &[("SKIP", "true")],
        );
        assert!(
            !SetupCommand::parse(&s).installs_dpf(),
            "a control assigned through a reference is read as setup.sh will see it"
        );
        let s = setup("./setup.sh", &[("NICO_CORE_IMAGE_TAG", "v$1")]);
        assert!(
            matches!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Plain("v$1")
            ),
            "a setup.env value is a literal, never expanded"
        );
    }

    #[test]
    fn install_variables_must_be_true_or_false_unless_overridden() {
        let with_env = |command: &str, pairs: &[(&str, &str)]| {
            let setup = Setup {
                command: command.to_string(),
                env: pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), EnvValue::Plain(v.to_string())))
                    .collect(),
            };
            SetupCommand::parse(&setup)
        };
        let c = with_env("./setup.sh", &[("NICO_INSTALL_DPF", "yes")]);
        assert_eq!(
            c.env_error.as_deref(),
            Some("NICO_INSTALL_DPF must be true or false (got 'yes')")
        );
        let c = with_env("./setup.sh --skip-dpf", &[("NICO_INSTALL_DPF", "yes")]);
        assert!(c.env_error.is_none(), "a switch overrides the variable");
        let c = with_env(
            "./setup.sh",
            &[("NICO_INSTALL_DPF", "yes"), ("NICO_SKIP_DPF", "true")],
        );
        assert!(c.env_error.is_none(), "NICO_SKIP_DPF=true overrides it too");
        let c = with_env(
            "env -u NICO_SKIP_RMS ./setup.sh",
            &[("NICO_SKIP_RMS", "true")],
        );
        assert!(
            c.installs_rms(),
            "`env -u` removes the variable setup.sh would have seen"
        );
        let c = with_env("env -i ./setup.sh", &[("NICO_SKIP_DPF", "true")]);
        assert!(
            c.installs_dpf(),
            "`env -i` clears the inherited environment"
        );
        let c = with_env("env -i NICO_SKIP_DPF=true ./setup.sh", &[]);
        assert!(
            !c.installs_dpf(),
            "an assignment on the env line survives `-i`"
        );
        let c = with_env("./setup.sh", &[("NICO_INSTALL_DPF", "")]);
        assert!(
            c.env_error.is_none() && c.installs_dpf(),
            "an empty value is unset: the default"
        );
        let c = with_env("NICO_INSTALL_RMS=1 ./setup.sh", &[]);
        assert_eq!(
            c.env_error.as_deref(),
            Some("NICO_INSTALL_RMS must be true or false (got '1')")
        );
    }

    #[test]
    fn the_last_opposing_switch_wins() {
        let c = cmd("./setup.sh --skip-dpf --install-dpf");
        assert!(c.installs_dpf());
        let c = cmd("./setup.sh --install-rms --skip-rms");
        assert!(!c.installs_rms());
    }

    #[test]
    fn a_double_quoted_backslash_stays_unless_it_escapes() {
        let c = cmd(r#"./setup.sh --core-values "values/my\ site.yaml" --metallb-config "a\"b""#);
        assert_eq!(c.core_values.as_deref(), Some(r"values/my\ site.yaml"));
        assert_eq!(c.metallb_config.as_deref(), Some(r#"a"b"#));
    }

    fn plain_setup(command: &str, env: &[(&str, &str)]) -> Setup {
        Setup {
            command: command.to_string(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), EnvValue::Plain(v.to_string())))
                .collect(),
        }
    }

    /// A quoted or escaped `$` is text the shell passes as written: it is not followed,
    /// and a path holding one reads back as written.
    #[test]
    fn a_quoted_dollar_is_literal_text() {
        let s = plain_setup("NICO_CORE_IMAGE_TAG='$TAG' ./setup.sh", &[("TAG", "v2")]);
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Plain("$TAG"),
            "single quotes pass the dollar sign through"
        );
        let s = plain_setup(
            r#"NICO_CORE_IMAGE_TAG="\$TAG" ./setup.sh"#,
            &[("TAG", "v2")],
        );
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Plain("$TAG")
        );
        let s = plain_setup(r#"NICO_CORE_IMAGE_TAG="$TAG" ./setup.sh"#, &[("TAG", "v2")]);
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Plain("v2"),
            "double quotes expand"
        );
        let c = cmd("./setup.sh --core-values 'values/a$b.yaml' --skip-rms");
        assert_eq!(c.core_values.as_deref(), Some("values/a$b.yaml"));
        assert!(c.unexpanded.is_empty(), "{:?}", c.unexpanded);
    }

    /// The outer shell expands a double-quoted `bash -c` string before the inner shell
    /// reads it, in the outer shell's environment; a single-quoted one reaches the inner
    /// shell as written, and so does an escaped `$`.
    #[test]
    fn a_double_quoted_bash_c_string_is_expanded_by_the_outer_shell() {
        let s = plain_setup(
            r#"env TAG=v2 bash -c "NICO_CORE_IMAGE_TAG=$TAG ./setup.sh --skip-dpf --skip-rms""#,
            &[("TAG", "v1")],
        );
        let c = SetupCommand::parse(&s);
        assert_eq!(
            c.variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Plain("v1"),
            "the outer shell expanded $TAG before env set it"
        );
        assert!(!c.installs_dpf() && !c.installs_rms());
        let s = plain_setup(
            "env TAG=v2 bash -c 'NICO_CORE_IMAGE_TAG=$TAG ./setup.sh --skip-dpf --skip-rms'",
            &[("TAG", "v1")],
        );
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Plain("v2")
        );
        let s = plain_setup(
            r#"env FLAGS=--skip-dpf bash -c "./setup.sh $FLAGS""#,
            &[("FLAGS", "--skip-rms")],
        );
        let c = SetupCommand::parse(&s);
        assert!(
            c.installs_dpf() && !c.installs_rms(),
            "the outer shell's FLAGS is the one expanded"
        );
        let s = plain_setup(
            r#"bash -c "NICO_CORE_IMAGE_TAG=\$TAG ./setup.sh""#,
            &[("TAG", "v1")],
        );
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Plain("v1"),
            "an escaped dollar reaches the inner shell, which expands it"
        );
    }

    /// An outer value this reading cannot see stays unknown through the inner shell: the
    /// inner `env` does not stand in for it. A substitution in the string is opaque.
    #[test]
    fn an_unreadable_outer_expansion_stays_unknown_inside_bash_c() {
        let c = with(
            r#"env FLAGS=--skip-dpf bash -c "./setup.sh $FLAGS""#,
            &[("FLAGS", secret())],
        );
        assert!(
            c.installs_dpf(),
            "the outer shell expanded a value this reading cannot see; the inner FLAGS is not it"
        );
        assert!(!c.unexpanded.is_empty(), "{:?}", c.unexpanded);
        assert!(
            c.unexpanded.iter().all(|w| !w.contains(UNKNOWN)),
            "the mark is not shown: {:?}",
            c.unexpanded
        );
        // Inside inner single quotes the expanded value is still the outer shell's, unknown
        // here: not the literal text the quotes would make of a `$`.
        let s = Setup {
            command: r#"bash -c "NICO_IMAGE_REGISTRY='$REGISTRY' ./setup.sh""#.to_string(),
            env: [("REGISTRY".to_string(), secret())].into_iter().collect(),
        };
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_IMAGE_REGISTRY", &s),
            Resolved::Expression
        );
        let c = with(
            "env FLAGS=--skip-dpf bash -c './setup.sh $FLAGS'",
            &[("FLAGS", secret())],
        );
        assert!(!c.installs_dpf(), "the inner shell expands the inner FLAGS");
        let c = with(
            r#"bash -c "./setup.sh --core-values $(printf '%s' 'values/$SITE.yaml') --skip-rms""#,
            &[("SITE", EnvValue::Plain("a'b".into()))],
        );
        assert!(c.parse_error.is_none(), "{:?}", c.parse_error);
        assert!(!c.installs_rms());
        assert!(
            c.core_values
                .as_deref()
                .is_some_and(|v| v.starts_with("$(printf")),
            "the substitution is the operand, passed as written: {:?}",
            c.core_values
        );
    }

    /// A double-quoted expansion is one word, as the shell passes it; an unquoted one is
    /// split on whitespace.
    #[test]
    fn a_double_quoted_expansion_is_one_word() {
        let c = with(
            r#"env VALUES="$PATH_ALIAS" bash -c './setup.sh --core-values "$VALUES" --skip-rms'"#,
            &[("PATH_ALIAS", EnvValue::Plain("values/my site.yaml".into()))],
        );
        assert_eq!(c.core_values.as_deref(), Some("values/my site.yaml"));
        assert!(!c.installs_rms());
        assert!(c.switch_error.is_none(), "{:?}", c.switch_error);
        let c = with(
            "./setup.sh \"$FLAGS\"",
            &[("FLAGS", EnvValue::Plain("--skip-dpf --skip-rms".into()))],
        );
        assert!(
            c.switch_error.is_some(),
            "one word `--skip-dpf --skip-rms` is not a switch: {:?}",
            c.switches
        );
    }

    /// A quoted expansion ends where its quotes close: `"$CMD"s` is `$CMD` and `s`, a word
    /// this reading does not follow, never `$CMDs`. An outer substitution's output is
    /// unknown here, inner single quotes or not.
    #[test]
    fn a_quoted_expansion_ends_at_its_closing_quote() {
        let c = with(
            r#"bash -c "$CMD"s"#,
            &[
                ("CMD", EnvValue::Plain("./setup.sh --skip-rm".into())),
                ("CMDs", EnvValue::Plain("./setup.sh --skip-dpf".into())),
            ],
        );
        assert!(
            c.runs_setup_sh() && !c.installs_rms() && c.installs_dpf(),
            "`$CMD` then `s` is `./setup.sh --skip-rms`, as the shell reads it: {:?}",
            c.switches
        );
        let s = plain_setup(
            r#"NICO_CORE_IMAGE_TAG="$T"x ./setup.sh"#,
            &[("T", "v"), ("Tx", "v2")],
        );
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Expression
        );
        let s = plain_setup(
            r#"bash -c "NICO_CORE_IMAGE_TAG='$(printf v2)' ./setup.sh""#,
            &[],
        );
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Expression,
            "the outer substitution's output is not the literal source"
        );
    }

    /// An outer `${X:-v}` is a value this reading does not know, inner quotes or not; an
    /// unquoted expansion splits on bash's own separators, so a no-break space joins.
    #[test]
    fn complex_outer_expansions_are_unknown_and_fields_split_as_bash_does() {
        let s = plain_setup(
            r#"bash -c "NICO_CORE_IMAGE_TAG='${TAG:-v2}' ./setup.sh""#,
            &[],
        );
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Expression
        );
        let c = with(
            "./setup.sh $FLAGS",
            &[(
                "FLAGS",
                EnvValue::Plain("--skip-dpf\u{A0}--skip-rms".into()),
            )],
        );
        assert!(
            c.switch_error.is_some() && c.installs_dpf(),
            "one field, not two switches: {:?}",
            c.switches
        );
    }

    /// A `cd` changes the directory in command position only: as an argument it is a word
    /// like any other.
    #[test]
    fn cd_counts_in_command_position_only() {
        assert!(!cmd("echo cd; ./setup.sh").changes_dir());
        assert!(cmd("cd /srv && ./setup.sh").changes_dir());
        assert!(cmd("X=1 cd /srv; ./setup.sh").changes_dir());
        assert!(cmd("bash -c 'cd /srv && ./setup.sh'").changes_dir());
        // A `cd` after the invocation changes nothing setup.sh has read.
        assert!(!cmd("./setup.sh && cd /tmp").changes_dir());
        // A background `cd` runs in a subshell of its own.
        assert!(!cmd("cd /tmp & ./setup.sh").changes_dir());
        // A child shell's `cd` stays in the child; the parent's reaches its children.
        assert!(!cmd("bash -c 'cd /tmp'; ./setup.sh").changes_dir());
        assert!(!cmd("bash -c 'cd /tmp'; bash -c './setup.sh'").changes_dir());
        assert!(cmd("cd /tmp; bash -c './setup.sh'").changes_dir());
        // A `cd` in a subshell ends with the parenthesis.
        assert!(!cmd("(cd /tmp); ./setup.sh").changes_dir());
        assert!(cmd("(cd /tmp && ./setup.sh)").changes_dir());
    }

    /// An unquoted `bash -c $COMMAND` is split by the shell: the first word is the string
    /// to run, the rest `$0` and positional parameters; a double-quoted one is the string.
    #[test]
    fn an_unquoted_bash_c_expansion_is_split_before_the_string_is_read() {
        let command = EnvValue::Plain("./setup.sh --skip-dpf".into());
        let c = with("bash -c $COMMAND", &[("COMMAND", command.clone())]);
        assert!(
            c.runs_setup_sh() && c.installs_dpf(),
            "--skip-dpf is $0, not a switch"
        );
        let c = with(r#"bash -c "$COMMAND""#, &[("COMMAND", command)]);
        assert!(c.runs_setup_sh() && !c.installs_dpf());
        // The first word is passed as written; the inner shell expands what it holds and
        // splits the result, which this reading follows for a word mixing text with one
        // readable reference.
        let c = with(
            "env FLAGS=' --skip-dpf' bash -c $COMMAND",
            &[("COMMAND", EnvValue::Plain("./setup.sh$FLAGS".into()))],
        );
        assert!(
            c.runs_setup_sh() && !c.installs_dpf(),
            "the inner shell expands FLAGS and splits the word into setup.sh and its switch"
        );
        // A word mixing the reference with other text splits in ways not modelled: the
        // string is unknown rather than read as the whole value.
        let c = with(
            "bash -c $COMMAND';'",
            &[("COMMAND", EnvValue::Plain("./setup.sh --skip-dpf".into()))],
        );
        assert!(!c.runs_setup_sh(), "{:?}", c.switches);
    }

    /// Quoted text right after an expansion is a suffix of its value, not part of the name:
    /// `$TAG'prod'` is `$TAG` then `prod`, which this tool does not concatenate, so the value
    /// is unreadable rather than another variable's.
    #[test]
    fn a_quoted_suffix_does_not_extend_the_name() {
        for command in [
            "NICO_CORE_IMAGE_TAG=$TAG'prod' ./setup.sh",
            r#"NICO_CORE_IMAGE_TAG=$TAG"prod" ./setup.sh"#,
        ] {
            let s = plain_setup(command, &[("TAG", "v1"), ("TAGprod", "v2")]);
            assert_eq!(
                SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
                Resolved::Expression,
                "{command}"
            );
        }
    }

    /// An unquoted expansion in an `env` argument is split as bash splits it: the first field
    /// is the value, so a trailing blank in `setup.env` does not defeat `NICO_SKIP_RMS`; a
    /// quoted one, and an assignment before the command, keep the blank.
    #[test]
    fn an_unquoted_env_argument_expansion_is_split() {
        let blank = [("SKIP", EnvValue::Plain("true ".into()))];
        let c = with("env NICO_SKIP_RMS=$SKIP ./setup.sh", &blank);
        assert!(!c.installs_rms(), "the first field `true` skips RMS");
        let c = with(r#"env NICO_SKIP_RMS="$SKIP" ./setup.sh"#, &blank);
        assert!(c.installs_rms(), "the quoted value `true ` is not `true`");
        let c = with("NICO_SKIP_RMS=$SKIP ./setup.sh", &blank);
        assert!(
            c.installs_rms(),
            "an assignment before the command is not split"
        );
        // The split applies where the `env` argument is resolved from an inner shell too.
        let c = with(
            "env SKIP=$MODE bash -c 'NICO_SKIP_RMS=$SKIP ./setup.sh'",
            &[("MODE", EnvValue::Plain("true ".into()))],
        );
        assert!(
            !c.installs_rms(),
            "the outer env passes SKIP=true to the inner shell"
        );
        // A second field becomes the program `env` runs: nothing is claimed from it.
        let c = with(
            "env NICO_SKIP_RMS=$MODE ./setup.sh",
            &[("MODE", EnvValue::Plain("true extra".into()))],
        );
        assert!(
            c.installs_rms(),
            "an expansion that adds a word is not read as a value"
        );
        let c = with(
            "env NICO_SKIP_RMS=$MODE ./setup.sh",
            &[("MODE", EnvValue::Plain(" true".into()))],
        );
        assert!(
            c.installs_rms(),
            "a leading blank splits `NAME=` from the value"
        );
    }

    /// An unset variable expands to nothing: dropped unquoted, one empty word in double
    /// quotes, so the next operand is read where bash reads it.
    #[test]
    fn an_unset_argument_expands_to_nothing() {
        let c = with(
            "env -i bash -c './setup.sh --core-values $VALUES values/nico-core.yaml --skip-rms'",
            &[],
        );
        assert_eq!(c.core_values.as_deref(), Some("values/nico-core.yaml"));
        assert!(c.switch_error.is_none(), "{:?}", c.switch_error);
        assert!(!c.installs_rms());
        let c = with(
            r#"env -i bash -c './setup.sh --core-values "$VALUES" --skip-rms'"#,
            &[],
        );
        assert_eq!(c.core_values.as_deref(), Some(""));
    }

    /// An unquoted expansion with nothing in it produces no argument, so the `bash -c`
    /// string is the word after it; double-quoted, it is an empty string that runs nothing.
    #[test]
    fn an_empty_expansion_before_the_bash_c_string_vanishes() {
        let empty = [("EMPTY", EnvValue::Plain(String::new()))];
        let c = with("bash -c $EMPTY './setup.sh --skip-rms'", &empty);
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "{:?}",
            c.parse_error
        );
        let c = with(r#"bash -c "$EMPTY" './setup.sh --skip-rms'"#, &empty);
        assert!(!c.runs_setup_sh(), "an empty string is the command");
        let c = with("bash -c $EMPTY'' './setup.sh --skip-rms'", &[]);
        assert!(
            !c.unknown_invocation,
            "an empty string is known, not unreadable"
        );
        assert!(
            !c.runs_setup_sh(),
            "an explicit empty quote is the command too"
        );
        let c = with("env -i bash -c $UNSET './setup.sh --skip-rms'", &[]);
        assert!(c.runs_setup_sh() && !c.installs_rms());
    }

    /// An unreadable operand expanded unquoted may add words (`$VALUES` holding a path and a
    /// switch): it is reported among the unreadable words; double-quoted it is one word.
    #[test]
    fn an_unreadable_unquoted_operand_may_add_arguments() {
        let c = with(
            "./setup.sh -y --core-values $VALUES --skip-rms",
            &[("VALUES", secret())],
        );
        assert_eq!(c.core_values.as_deref(), Some("$VALUES"));
        assert!(c.core_values_expands);
        assert_eq!(c.unexpanded, vec!["$VALUES".to_string()]);
        let c = with(
            r#"./setup.sh -y --core-values "$VALUES" --skip-rms"#,
            &[("VALUES", secret())],
        );
        assert!(c.core_values_expands);
        assert!(c.unexpanded.is_empty(), "{:?}", c.unexpanded);
        // A quoted part does not make the word one: the unquoted part still splits.
        let c = with(
            r#"./setup.sh -y --core-values "$PREFIX"$FLAGS --skip-rms"#,
            &[
                ("PREFIX", EnvValue::Plain("values/".into())),
                ("FLAGS", secret()),
            ],
        );
        assert!(c.core_values_expands);
        assert!(
            !c.unexpanded.is_empty(),
            "the unquoted $FLAGS may add words"
        );
    }

    /// A switch that takes a value and ends the line gets none: setup.sh exits 1, so the
    /// command is refused rather than read with the default file.
    #[test]
    fn a_trailing_values_switch_is_refused() {
        let c = with("./setup.sh -y --skip-rms --core-values", &[]);
        assert!(
            c.switch_error
                .as_deref()
                .is_some_and(|e| e.contains("--core-values")),
            "{:?}",
            c.switch_error
        );
    }

    /// Only the expansion in a mixed word splits: quoted text around it stays attached, so
    /// `"values/my site-"$SITE.yaml` is one path, on the line and inside `bash -c`.
    #[test]
    fn literal_text_around_an_expansion_stays_whole() {
        let site = [("SITE", EnvValue::Plain("west".into()))];
        for command in [
            r#"./setup.sh -y --core-values "values/my site-"$SITE.yaml --skip-rms"#,
            r#"bash -c './setup.sh -y --core-values "values/my site-"$SITE.yaml --skip-rms'"#,
        ] {
            let c = with(command, &site);
            assert_eq!(
                c.core_values.as_deref(),
                Some("values/my site-west.yaml"),
                "{command}"
            );
            assert!(c.switch_error.is_none(), "{command}: {:?}", c.switch_error);
            assert!(!c.installs_rms(), "{command}");
        }
        // A value with blanks splits at them, the ends joining the text around it.
        let c = with(
            "./setup.sh -y --core-values a$X.yaml --skip-rms",
            &[("X", EnvValue::Plain("1 2".into()))],
        );
        assert_eq!(c.core_values.as_deref(), Some("a1"));
        assert!(c.switch_error.is_some(), "2.yaml is an extra word");
    }

    /// A word the inner shell expands is expanded once: a `$` in the value reaches setup.sh
    /// as text, not as a second expansion.
    #[test]
    fn an_expanded_inner_word_is_not_expanded_again() {
        let c = with(
            "bash -c './setup.sh --core-values values/$SITE.yaml --skip-rms'",
            &[
                ("SITE", EnvValue::Plain("$OTHER".into())),
                ("OTHER", EnvValue::Plain("west".into())),
            ],
        );
        assert_eq!(c.core_values.as_deref(), Some("values/$OTHER.yaml"));
        assert!(!c.core_values_expands);
    }

    /// A `bash -c` string from a value this tool cannot see leaves the invocation unknown:
    /// nothing says another tool deploys the site. Behind a wrapper too.
    #[test]
    fn an_unreadable_bash_c_string_is_an_unknown_invocation() {
        let c = with(r#"bash -c "$DEPLOY""#, &[("DEPLOY", secret())]);
        assert!(!c.runs_setup_sh() && c.unknown_invocation);
        let c = with(r#"bash -c "env $DEPLOY""#, &[("DEPLOY", secret())]);
        assert!(!c.runs_setup_sh() && c.unknown_invocation);
        let c = with(
            r#"bash -c "env -u BASH_ENV $DEPLOY""#,
            &[("DEPLOY", secret())],
        );
        assert!(!c.runs_setup_sh() && c.unknown_invocation);
        // `timeout` takes a duration before the program word.
        let c = with(r#"bash -c "timeout 120 $DEPLOY""#, &[("DEPLOY", secret())]);
        assert!(!c.runs_setup_sh() && c.unknown_invocation);
        // The words inside an unreadable expression are not the command's, operators in
        // its fallback included: the expansion is one word before the inner shell reads it.
        for command in [
            r#"bash -c "${DEPLOY:-echo ./setup.sh --skip-dpf }""#,
            r#"bash -c "${DEPLOY:-:;./setup.sh;:}""#,
            r#"bash -c "${DEPLOY:-: && ./setup.sh | cat}""#,
        ] {
            let c = with(command, &[("DEPLOY", secret())]);
            assert!(
                !c.runs_setup_sh() && c.unknown_invocation,
                "{command}: {:?}",
                c.parse_error
            );
        }
        let c = with(
            r#"bash -c "${DEPLOY:-echo ./setup.sh --skip-dpf }""#,
            &[("DEPLOY", secret())],
        );
        assert!(
            !c.runs_setup_sh() && c.unknown_invocation,
            "{:?}",
            c.parse_error
        );
        // A `#` comment inside the substitution hides its apostrophe from the scan.
        let c = with(
            "bash -c \"./setup.sh $(printf values/core.yaml # user's path\n) --skip-rms\"",
            &[],
        );
        assert!(c.parse_error.is_none(), "{:?}", c.parse_error);
        assert!(
            !c.installs_rms(),
            "the switch after the substitution is read"
        );
        // A substitution's parentheses stay out of the inner lexer's way.
        let c = with(
            r#"bash -c "./setup.sh --core-values $(printf 'values/core.yaml' '(') --skip-rms""#,
            &[],
        );
        assert!(c.parse_error.is_none(), "{:?}", c.parse_error);
        assert!(c.runs_setup_sh() && !c.installs_rms());
        let c = with("python3 tools/deploy.py --site dc1", &[]);
        assert!(!c.runs_setup_sh() && !c.unknown_invocation);
    }

    /// An explicit empty quote beside an unset reference (`$EMPTY''`) is an empty operand,
    /// as bash passes it; a bare unset reference still disappears.
    #[test]
    fn an_explicit_empty_quote_is_an_empty_operand() {
        let c = with(
            "env -i bash -c './setup.sh --core-values $EMPTY'\\'''\\'' values/nico-core.yaml --skip-rms'",
            &[],
        );
        assert_eq!(c.core_values.as_deref(), Some(""), "{:?}", c.parse_error);
        assert!(
            c.switch_error.is_some(),
            "values/nico-core.yaml is then an extra word"
        );
        // Set but empty, the same: the explicit quote keeps the empty operand.
        let c = with(
            "./setup.sh --core-values $EMPTY'' values/nico-core.yaml --skip-rms",
            &[("EMPTY", EnvValue::Plain(String::new()))],
        );
        assert_eq!(c.core_values.as_deref(), Some(""));
        assert!(c.switch_error.is_some());
    }

    /// An explicit empty quote before an unset reference (`''$EMPTY`) keeps the word, as
    /// one after it does: `bash -c ''$EMPTY '…'` runs an empty command, the string after
    /// it being `$0`.
    #[test]
    fn a_leading_explicit_empty_quote_keeps_the_word() {
        for command in [
            "bash -c ''$EMPTY './setup.sh --skip-rms'",
            "bash -c \"\"$EMPTY './setup.sh --skip-rms'",
        ] {
            let c = with(command, &[]);
            assert!(
                !c.runs_setup_sh() && !c.unknown_invocation,
                "{command}: {:?} {:?}",
                c.parse_error,
                c.unexpanded
            );
        }
        let c = with(
            "./setup.sh --core-values ''$EMPTY values/nico-core.yaml --skip-rms",
            &[],
        );
        assert_eq!(c.core_values.as_deref(), Some(""), "{:?}", c.parse_error);
        assert!(c.switch_error.is_some(), "the file is then an extra word");
    }

    /// An unquoted bare reference splits into the program and its switches, as bash runs
    /// it; quoted, it is one word that names no script.
    #[test]
    fn an_unquoted_reference_splits_into_the_program_and_its_switches() {
        let run = ("RUN", EnvValue::Plain("./setup.sh --skip-rms".into()));
        let c = with("$RUN", std::slice::from_ref(&run));
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "{:?}",
            c.parse_error
        );
        let c = with("\"$RUN\"", &[run]);
        assert!(!c.runs_setup_sh());
    }

    /// A reference stored in a layer is followed (`RUN="$RUN_ALIAS"`), inside `bash -c` too.
    #[test]
    fn an_inherited_alias_is_followed_to_the_script() {
        let c = with(
            "env RUN=\"$RUN_ALIAS\" bash -c '\"$RUN\" --skip-rms'",
            &[("RUN_ALIAS", EnvValue::Plain("./setup.sh".into()))],
        );
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "{:?}",
            c.parse_error
        );
    }

    /// An inner program word the outer shell passes unchanged (`'"$DEPLOY"'`) is read in the
    /// inner shell's environment: from a secret, it is an unknown invocation.
    #[test]
    fn an_unreadable_inner_program_is_an_unknown_invocation() {
        let c = with("bash -c '\"$DEPLOY\" --skip-rms'", &[("DEPLOY", secret())]);
        assert!(!c.runs_setup_sh() && c.unknown_invocation);
        let c = with(
            "bash -c '\"$DEPLOY\" --skip-rms'",
            &[("DEPLOY", EnvValue::Plain("./setup.sh".into()))],
        );
        assert!(c.runs_setup_sh() && !c.unknown_invocation && !c.installs_rms());
    }

    /// A program word with a readable expansion in it (`"$DIR/setup.sh"`) names the script
    /// as the shell passes it.
    #[test]
    fn a_program_word_with_a_readable_expansion_names_the_script() {
        let c = with(
            r#""$DIR/setup.sh" --skip-rms"#,
            &[("DIR", EnvValue::Plain("/opt/nico/helm-prereqs".into()))],
        );
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "{:?} {:?}",
            c.parse_error,
            c.unexpanded
        );
        let c = with(
            r#"env -i bash -c '"$DIR/setup.sh" --skip-rms'"#,
            &[("DIR", EnvValue::Plain("/opt/nico/helm-prereqs".into()))],
        );
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "{:?} {:?}",
            c.parse_error,
            c.unexpanded
        );
    }

    /// A comment at the start of an outer substitution does not reach the inner lexer as
    /// comment syntax: the switches after the substitution are still read.
    #[test]
    fn a_comment_inside_an_outer_substitution_stays_opaque() {
        let c = with(
            "bash -c \"./setup.sh $(# path\nprintf values/core.yaml) --skip-rms\"",
            &[],
        );
        assert!(c.parse_error.is_none(), "{:?}", c.parse_error);
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "{:?} {:?}",
            c.parse_error,
            c.unexpanded
        );
    }

    /// `bash -c` whose only operand expands to nothing has no command string, which bash
    /// refuses; an empty string in double quotes is a command string.
    #[test]
    fn a_bash_c_with_no_operand_left_is_an_error() {
        let c = with("bash -c $EMPTY", &[]);
        assert_eq!(
            c.parse_error.as_deref(),
            Some("bash -c has no command string: its operand expands to nothing")
        );
        let c = with("bash -c \"$EMPTY\"", &[]);
        assert!(c.parse_error.is_none(), "{:?}", c.parse_error);
    }

    /// An `env` assignment whose value is blanks alone is an empty value with no further
    /// word; a value starting with a blank and holding a field is split, unreadable here.
    #[test]
    fn a_blank_env_value_is_empty_not_split() {
        let c = with(
            "env NICO_SKIP_RMS=$MODE ./setup.sh",
            &[("MODE", EnvValue::Plain(" ".into()))],
        );
        assert!(c.env_error.is_none(), "{:?}", c.env_error);
        assert!(c.installs_rms());
        let c = with(
            "env NICO_SKIP_RMS=$MODE ./setup.sh",
            &[("MODE", EnvValue::Plain(" true".into()))],
        );
        assert!(c.env_error.is_some());
    }

    /// A field of the expanded program word is passed as it is: `$RUN` holding
    /// `./setup.sh --core-values $VALUES` gives setup.sh a literal `$VALUES` operand, which
    /// is what is compared; a separate word is expanded as the shell expands it.
    #[test]
    fn fields_of_the_expanded_program_word_are_not_expanded_again() {
        let env = [
            (
                "RUN",
                EnvValue::Plain("./setup.sh --core-values $VALUES --skip-rms".into()),
            ),
            ("VALUES", EnvValue::Plain("values/other.yaml".into())),
        ];
        let c = with("$RUN", &env);
        assert!(c.runs_setup_sh() && c.has("--skip-rms"));
        assert_eq!(c.core_values.as_deref(), Some("$VALUES"));
        assert!(!c.core_values_expands && c.unexpanded.is_empty());
        let c = with("$RUN --core-values $VALUES", &env);
        assert_eq!(c.core_values.as_deref(), Some("values/other.yaml"));
    }

    /// A character the tokenizer uses as a mark is kept when it is the user's own text,
    /// quoted or not.
    #[test]
    fn a_users_mark_character_is_text() {
        let odd = format!("x{UNKNOWN}{DQUOTED}{BOUNDARY}y.yaml");
        for command in [
            format!("./setup.sh --core-values '{odd}' --skip-rms"),
            format!("./setup.sh --core-values \"{odd}\" --skip-rms"),
            format!("./setup.sh --core-values {odd} --skip-rms"),
            format!("bash -c './setup.sh --core-values \"{odd}\" --skip-rms'"),
            format!("bash -c \"./setup.sh --core-values '{odd}' --skip-rms\""),
        ] {
            let c = with(&command, &[]);
            assert_eq!(c.core_values.as_deref(), Some(odd.as_str()), "{command:?}");
            assert!(
                c.unexpanded.is_empty() && !c.unknown_invocation,
                "{command:?}"
            );
        }
    }

    /// A control variable assigned a shell expression is reported as one, not as a secret.
    #[test]
    fn a_control_variable_from_an_expression_is_named_as_one() {
        let c = with("NICO_INSTALL_RMS=$(cat flag) ./setup.sh", &[]);
        assert_eq!(
            c.env_error.as_deref(),
            Some(
                "NICO_INSTALL_RMS is a shell expression the gate cannot read; set a plain value or decide it with --skip-rms/--install-rms"
            )
        );
    }

    /// The source of an outer substitution is not re-read by the inner lexer: a quote in
    /// it (`"it's"`) opens nothing there.
    #[test]
    fn a_substitutions_source_is_opaque_to_the_inner_shell() {
        let c = with(
            r#"bash -c "echo '$(printf %.2s "it's")' && ./setup.sh --skip-rms""#,
            &[],
        );
        assert!(c.parse_error.is_none(), "{:?}", c.parse_error);
        assert!(c.runs_setup_sh() && !c.installs_rms());
    }

    /// `$$` inside double quotes is the process id, an expansion this tool cannot read.
    #[test]
    fn a_quoted_pid_expansion_is_unreadable() {
        let s = plain_setup(r#"./setup.sh -y --core-values "values/core-$$.yaml""#, &[]);
        let c = SetupCommand::parse(&s);
        assert!(c.core_values_expands, "{:?}", c.core_values);
    }

    /// A `$` before anything but a name, `{`, `(` or a special parameter is text bash passes
    /// as written: `values/cost$.yaml` is a path, not an expression.
    #[test]
    fn a_dollar_that_expands_nothing_is_text() {
        let s = plain_setup("./setup.sh -y --core-values values/cost$.yaml", &[]);
        let c = SetupCommand::parse(&s);
        assert_eq!(c.core_values.as_deref(), Some("values/cost$.yaml"));
        assert!(!c.core_values_expands);
        let s = plain_setup("./setup.sh -y --core-values values/$SITE.yaml", &[]);
        assert!(SetupCommand::parse(&s).core_values_expands);
    }

    /// A `bash -c` operand mixing an unquoted expansion with quoted text is split by the
    /// outer shell in ways not modelled here (`$CMD"$SUFFIX"` runs `$CMD`'s first word with
    /// the rest as `$0`): the string is unknown, so nothing is claimed about the command.
    #[test]
    fn a_partly_quoted_bash_c_operand_is_unknown() {
        let c = with(
            r#"bash -c $CMD"$SUFFIX""#,
            &[
                ("CMD", EnvValue::Plain("./setup.sh --skip-rms".into())),
                ("SUFFIX", EnvValue::Plain(" --skip-dpf".into())),
            ],
        );
        assert!(
            c.installs_rms() && c.installs_dpf(),
            "no switch is read from an unknown string"
        );
        assert!(
            !c.runs_setup_sh(),
            "an unknown string runs nothing this tool can name"
        );
        let c = with(
            r#"bash -c "$CMD""#,
            &[("CMD", EnvValue::Plain("./setup.sh --skip-rms".into()))],
        );
        assert!(
            c.runs_setup_sh() && !c.installs_rms(),
            "a wholly quoted operand is one string"
        );
    }

    /// A chain of bare references is followed assignment by assignment, each from where
    /// the shell expands it.
    #[test]
    fn chained_references_are_followed() {
        let c = with(
            "ALIAS=$SOURCE NICO_INSTALL_DPF=$ALIAS ./setup.sh",
            &[("SOURCE", EnvValue::Plain("false".into()))],
        );
        assert!(
            !c.installs_dpf(),
            "ALIAS=$SOURCE resolves to false, then NICO_INSTALL_DPF=$ALIAS"
        );
        assert!(c.env_error.is_none(), "{:?}", c.env_error);
        let s = plain_setup(
            "A=$SRC B=$A NICO_CORE_IMAGE_TAG=$B ./setup.sh",
            &[("SRC", "v1")],
        );
        assert_eq!(
            SetupCommand::parse(&s).variable("NICO_CORE_IMAGE_TAG", &s),
            Resolved::Plain("v1"),
            "each reference reads the assignments before it, then the environment"
        );
    }

    #[test]
    fn an_unterminated_quote_is_reported() {
        let c = cmd(r#"./setup.sh "--skip-dpf"#);
        assert_eq!(c.parse_error.as_deref(), Some("unterminated double quote"));
    }
}

/// The environment variables `setup.sh` reads: every `${NAME:-default}` input of the script
/// (`helm-prereqs/setup.sh`), the undefaulted ones it requires, and `KUBECONFIG`, which
/// kubectl reads for it. A variable outside this list is one setup.sh ignores, so a
/// misspelling in `setup.env` would pass silently; `config.setup.env` warns on it. A test
/// keeps the list equal to the script's.
pub(crate) const SETUP_SH_VARIABLES: &[&str] = &[
    "CERT_MANAGER_NS",
    "KEYCLOAK_NS",
    "KUBECONFIG",
    "NICO_CORE_IMAGE_TAG",
    "NICO_DPF_BMC_ROOT_PASSWORD",
    "NICO_DPF_CP_LABEL_VALUE",
    "NICO_DPF_DHCP_SERVER_CHART_VERSION",
    "NICO_DPF_DPU_AGENT_CHART_VERSION",
    "NICO_DPF_DPU_CLUSTER_VIP",
    "NICO_DPF_DPU_INTERFACE",
    "NICO_DPF_EXISTING_CLUSTER_KUBECONFIG",
    "NICO_DPF_FMDS_CHART_VERSION",
    "NICO_DPF_HELM_REPO_CARBIDE",
    "NICO_DPF_HELM_REPO_HTTPS",
    "NICO_DPF_HELM_REPO_OCI",
    "NICO_DPF_IMAGE_PULL_SECRET",
    "NICO_DPF_IMAGE_REPO",
    "NICO_DPF_IMAGE_TAG",
    "NICO_DPF_K8S_API_PORT",
    "NICO_DPF_K8S_API_VIP",
    "NICO_DPF_METALLB_POOL",
    "NICO_DPF_NGC_API_KEY",
    "NICO_DPF_NICO_NGC_API_KEY",
    "NICO_DPF_OTEL_CHART_VERSION",
    "NICO_DPF_SRC",
    "NICO_IMAGE_REGISTRY",
    "NICO_INSTALL_CONTOUR",
    "NICO_INSTALL_DPF",
    "NICO_INSTALL_RMS",
    "NICO_INSTALL_VAULT",
    "NICO_KMIP_CLIENT_DIR",
    "NICO_MANAGE_DEFAULT_STORAGE_CLASS",
    "NICO_ORG",
    "NICO_REST_DIR",
    "NICO_REST_HELM_DIR",
    "NICO_REST_IMAGE_TAG",
    "NICO_RMS_CHART",
    "NICO_RMS_IMAGE_REPO",
    "NICO_RMS_IMAGE_TAG",
    "NICO_RMS_NGC_API_KEY",
    "NICO_SERVICEMONITORS",
    "NICO_SITE_NAME",
    "NICO_SITE_UUID",
    "NICO_SKIP_DPF",
    "NICO_SKIP_RMS",
    "NICO_SKIP_VAULT",
    "NICO_STORAGE_CLASS",
    "REGISTRY_PULL_SECRET",
    "REGISTRY_PULL_USERNAME",
    "VAULT_NS",
    "WITH_OBSERVABILITY",
];

#[cfg(test)]
mod variable_tests {
    use super::SETUP_SH_VARIABLES;

    const SETUP_SH: &str = include_str!("../../../helm-prereqs/setup.sh");

    /// Variables the script defaults with `${NAME:-...}` but assigns itself before reading,
    /// so the environment cannot set them.
    const INTERNAL: &[&str] = &["CORE_VALUES"];

    /// The names the script defaults from the environment: `${NAME:-`, `${NAME:=` or
    /// `${NAME:?` with an upper-case name not starting with `_`.
    fn defaulted_in_script() -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (i, _) in SETUP_SH.match_indices("${") {
            let rest = &SETUP_SH[i + 2..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                .collect();
            let after = &rest[name.len()..];
            if !name.is_empty()
                && !name.starts_with('_')
                && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && (after.starts_with(":-") || after.starts_with(":=") || after.starts_with(":?"))
                && !out.contains(&name)
            {
                out.push(name);
            }
        }
        out.sort();
        out
    }

    /// Every variable the script defaults from the environment is in the list, and every
    /// listed variable is one the script mentions: the list follows setup.sh, both ways.
    #[test]
    fn the_list_follows_setup_sh() {
        let missing: Vec<String> = defaulted_in_script()
            .into_iter()
            .filter(|n| {
                !INTERNAL.contains(&n.as_str()) && !SETUP_SH_VARIABLES.contains(&n.as_str())
            })
            .collect();
        assert!(
            missing.is_empty(),
            "setup.sh reads these; add them to SETUP_SH_VARIABLES: {missing:?}"
        );
        let stale: Vec<&&str> = SETUP_SH_VARIABLES
            .iter()
            .filter(|n| {
                !SETUP_SH.contains(&format!("${{{n}"))
                    && !SETUP_SH.contains(&format!("${n}"))
                    && !SETUP_SH.contains(**n)
            })
            .collect();
        assert!(stale.is_empty(), "setup.sh no longer mentions: {stale:?}");
        let mut sorted = SETUP_SH_VARIABLES.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, SETUP_SH_VARIABLES, "keep the list sorted");
    }
}
