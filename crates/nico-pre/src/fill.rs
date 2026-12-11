/*
 * SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! `nico-pre site-def --fill <PATH>`: a prompt loop over a site definition's `REQUIRED`
//! values, in file order, each answered in place and saved as given. It writes the file
//! only; `nico-pre validate` is the separate step. Text shown comes from the file's own
//! comments, `SITE-DEF.md`, the register and `register/notes.md`, never from this module.

use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::Path;

use eyre::{Context as _, eyre};
use indexmap::IndexMap;

use crate::check::ExitCode;
use crate::register::{Decision, Register};
use crate::sitedef::yaml_scalar;
use crate::sitedef_template::{REQUIRED, unfilled};

const NOTES: &str = include_str!("../register/notes.md");
const SITE_DEF_MD: &str = include_str!("../SITE-DEF.md");

/// The register notes by entry id: the body under each `## <id>` heading.
fn notes() -> IndexMap<&'static str, String> {
    let mut out: IndexMap<&'static str, String> = IndexMap::new();
    let mut current: Option<&'static str> = None;
    for line in NOTES.lines() {
        if let Some(id) = line.strip_prefix("## ") {
            current = Some(id.trim());
            out.entry(id.trim()).or_default();
        } else if let Some(id) = current {
            let body = out.entry(id).or_default();
            body.push_str(line);
            body.push('\n');
        }
    }
    for body in out.values_mut() {
        *body = body.trim().to_string();
    }
    out
}

/// `text` wrapped to `width` columns, every line indented by `indent` spaces.
fn para(out: &mut String, indent: usize, text: &str, width: usize) {
    let pad = " ".repeat(indent);
    for line in crate::report::wrap(text, width.saturating_sub(indent).max(20)) {
        let _ = writeln!(out, "{pad}{line}");
    }
}

/// One `REQUIRED` to answer: where it is, what the file says it means, and the register
/// entry when it is a decision.
struct Prompt<'a> {
    /// 1-based line.
    line: usize,
    /// Dotted key path, as `unfilled` reports it.
    path: String,
    /// The trailing `# ...` of the line, the template's one-line meaning.
    comment: String,
    decision: Option<&'a Decision>,
    /// The key takes a whole list, so the answer is written as one.
    sequence: bool,
    /// The line's value is a flow list of plain values (`dns: [REQUIRED]`, an older
    /// template's form; `[10.1.1.1, 10.1.1.2]` on a revisit), replaced whole by the answer.
    whole: bool,
    /// A derived decision the file carries as a comment (`  # dpf: Install   # recommended`):
    /// not pinned, read from the collaterals at validate time; an answer writes it live.
    commented: bool,
}

/// Every `REQUIRED` of `text`, in file order.
fn prompts<'a>(text: &str, reg: &'a Register) -> Vec<Prompt<'a>> {
    let mut all: Vec<Prompt<'a>> = unfilled(text)
        .into_iter()
        .map(|(line, path)| prompt_for(text, line, path, reg))
        .collect();
    all.extend(unpinned(text, reg));
    // File order; the placeholders of one line keep their order (the sort is stable).
    all.sort_by_key(|p| p.line);
    all
}

/// The derived decisions the file carries as comments, as the template writes them
/// (`  # dpf: Install   # recommended`): each is asked, so the provider pins it with one
/// keystroke or leaves it to the collaterals. The stated decisions' `implied by` comments
/// are not among them: an implied value is pinned only on purpose. Only a comment under the
/// top-level `decisions` key counts; the same text under another key is a comment. A
/// decision the file already states as a live key is not asked again, whatever comment of it
/// is left beside: pinning it would write a second key, and the loader keeps the last.
fn unpinned<'a>(text: &str, reg: &'a Register) -> Vec<Prompt<'a>> {
    // An unindented line that is neither a comment nor blank opens a top-level section.
    let opens_section = |l: &str| !l.trim().is_empty() && !l.starts_with([' ', '\t', '#']);
    let mut live: Vec<&str> = Vec::new();
    let mut in_decisions = false;
    for l in text.lines() {
        if opens_section(l) {
            in_decisions = l.starts_with("decisions:");
        } else if in_decisions
            && let Some(body) = l.strip_prefix("  ")
            && !body.starts_with([' ', '#'])
            && let Some((key, _)) = body.split_once(':')
        {
            live.push(key.trim().trim_matches(['"', '\'']));
        }
    }
    let mut in_decisions = false;
    text.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            if opens_section(l) {
                in_decisions = l.starts_with("decisions:");
            }
            if !in_decisions {
                return None;
            }
            let body = l.strip_prefix("  # ")?;
            let (key, rest) = body.split_once(':')?;
            let d = reg.get(key.trim())?;
            if d.stated || key.contains(' ') || live.contains(&d.id.as_str()) {
                return None;
            }
            let comment = crate::sitedef_template::comment_start(rest)
                .map(|p| rest[p..].trim().to_string())
                .unwrap_or_default();
            Some(Prompt {
                line: i + 1,
                path: format!("decisions.{}", d.id),
                comment,
                decision: Some(d),
                sequence: d.multiple,
                whole: false,
                commented: true,
            })
        })
        .collect()
}

/// The answer Enter gives a decision: the register's recommendation, else the code's
/// default when the files are silent; none for a site fact, which Enter leaves for later.
fn default_answer(p: &Prompt) -> Option<String> {
    let d = p.decision?;
    let names = d.recommended.as_deref().or(d.code_default.as_deref())?;
    answer_value(p, &names.replace(" ; ", ",")).ok()
}

/// The prompt for the key at `line`: the meaning from the line's comment, the register
/// entry when the key is a decision.
fn prompt_for<'a>(text: &str, line: usize, path: String, reg: &'a Register) -> Prompt<'a> {
    let comment = text
        .lines()
        .nth(line - 1)
        .and_then(|l| crate::sitedef_template::comment_start(l).map(|p| l.split_at(p)))
        .map(|(_, c)| c.trim().to_string())
        .unwrap_or_default();
    let decision = path.strip_prefix("decisions.").and_then(|id| reg.get(id));
    let whole = text
        .lines()
        .nth(line - 1)
        .map(|l| crate::sitedef_template::comment_start(l).map_or(l, |p| &l[..p]))
        .and_then(|code| code.split_once(':'))
        .is_some_and(|(_, v)| crate::sitedef_template::is_plain_list(v));
    let sequence =
        whole || crate::sitedef_template::expects_sequence(&path.split('.').collect::<Vec<_>>());
    Prompt {
        line,
        path,
        comment,
        decision,
        sequence,
        whole,
        commented: false,
    }
}

/// The question as printed: the key, its meaning, and for a decision the numbered
/// options with the recommendation and what each is checked by.
fn render(p: &Prompt, current: Option<&str>, width: usize) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\n{} (line {})", p.path, p.line);
    if let Some(v) = current {
        let _ = writeln!(out, "  current answer: {v}   (Enter keeps it)");
    }
    match p.decision {
        Some(d) => {
            let _ = writeln!(out, "  {}", d.title);
            let kind = if d.multiple {
                "any of (comma-separated numbers or names; `none` for an empty list)"
            } else {
                "one of (a number or a name)"
            };
            let _ = writeln!(out, "  {kind}:");
            for (i, o) in d.options.iter().enumerate() {
                let recommended = d
                    .recommended
                    .as_deref()
                    .is_some_and(|r| r.split(" ; ").any(|r| r == o.name));
                let _ = writeln!(
                    out,
                    "  {:>2}) {}{}",
                    i + 1,
                    o.name,
                    if recommended { "   (recommended)" } else { "" }
                );
                para(&mut out, 6, &o.text, width);
                if let Some(line) = o.coverage_line() {
                    para(&mut out, 6, &line, width);
                }
            }
        }
        None => {
            if !p.comment.is_empty() {
                para(&mut out, 2, &p.comment, width);
            }
        }
    }
    if p.commented {
        para(
            &mut out,
            2,
            "Not pinned: validate reads this decision from the collaterals and the setup \
             command. An answer pins it in the site definition; s leaves it unpinned.",
            width,
        );
    }
    let enter = match (current, default_answer(p)) {
        (Some(_), _) => "Enter keeps it".to_string(),
        (None, Some(v)) if p.commented => format!("Enter pins {v}"),
        (None, Some(v)) => format!("Enter takes {v}"),
        (None, None) => "Enter leaves it for later".to_string(),
    };
    para(
        &mut out,
        2,
        &format!(
            "{enter}, s leaves it for later, ? for more, b back to the previous key, q to stop; \
             Ctrl-C quits too, every answer is already saved"
        ),
        width,
    );
    out.push_str("> ");
    out
}

/// More on the key: the `SITE-DEF.md` row or section for it, and the register notes
/// for a decision.
fn help(p: &Prompt, notes: &IndexMap<&str, String>, width: usize) -> String {
    let mut out = String::new();
    if let Some(d) = p.decision {
        if let Some(n) = notes.get(d.id.as_str()).filter(|n| !n.is_empty()) {
            // The notes are paragraphs, each re-wrapped to the width; a fenced code block
            // keeps its lines, since a TOML or YAML example reads only line by line.
            for paragraph in n.split("\n\n") {
                out.push('\n');
                if paragraph.trim_start().starts_with("```") {
                    for line in paragraph
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("```"))
                    {
                        let _ = writeln!(out, "    {line}");
                    }
                } else {
                    para(&mut out, 2, paragraph, width);
                }
            }
        }
        if !d.source.is_empty() {
            out.push('\n');
            para(&mut out, 2, &format!("Read from: {}", d.source), width);
        }
    }
    // A decision is described by its notes and source above: the schema document has no row
    // for it, and its section would repeat the same text at every decision.
    if p.decision.is_none()
        && let Some(doc) = site_def_doc(&p.path)
    {
        out.push('\n');
        for item in reflow(&doc) {
            para(&mut out, 2, &item, width);
        }
    }
    if out.is_empty() {
        out.push_str("\n(no more is written about this key)\n");
    }
    out
}

/// `text` as items to wrap: the hard-wrapped lines of one paragraph or bullet joined into
/// one; a table row, a heading and every line of a fenced block kept on their own.
fn reflow(text: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    // The last item takes continuation lines.
    let mut open = false;
    // Inside a fenced block every line is an item of its own.
    let mut fenced = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            fenced = !fenced;
            items.push(t.to_string());
            open = false;
            continue;
        }
        if fenced {
            items.push(line.trim_end().to_string());
            continue;
        }
        if t.is_empty() {
            open = false;
            continue;
        }
        // A table row, a heading (`#` then a space) or a fence stands alone; a line that
        // merely starts with an inline code span or `#9638` continues the paragraph.
        let standalone = t.starts_with('|')
            || (t.starts_with('#') && t.trim_start_matches('#').starts_with(' '));
        if standalone || t.starts_with("- ") || t.starts_with("* ") || !open {
            items.push(t.to_string());
            open = !standalone;
        } else if let Some(last) = items.last_mut() {
            last.push(' ');
            last.push_str(t);
        }
    }
    items
}

/// The `SITE-DEF.md` table row whose first cell names the key (its last segment, or the
/// dotted path), else the section headed by the key's top-level segment.
fn site_def_doc(path: &str) -> Option<String> {
    let last = path.rsplit('.').next().unwrap_or(path);
    let row = SITE_DEF_MD.lines().find(|l| {
        let mut cells = l.trim_start_matches('|').split('|');
        let first = cells.next().map(str::trim).unwrap_or_default();
        first == format!("`{path}`") || first == format!("`{last}`")
    });
    if let Some(row) = row {
        let cells: Vec<&str> = row
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect();
        return Some(cells.join(" | "));
    }
    let top = path.split('.').next().unwrap_or(path);
    let mut lines = SITE_DEF_MD.lines();
    let heading = lines
        .by_ref()
        .find(|l| l.starts_with("## ") && l.contains(&format!("`{top}`")))?;
    let body: Vec<&str> = lines.take_while(|l| !l.starts_with("## ")).collect();
    Some(format!("{heading}\n{}", body.join("\n").trim()))
}

/// The text written for an answer, or why it is refused. A decision takes numbers or
/// option names; anything else is written as typed, quoted only when YAML would read it
/// otherwise.
fn answer_value(p: &Prompt, input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("empty".to_string());
    }
    // The placeholder is no answer: written, it would be asked again and break the count.
    if input == REQUIRED {
        return Err(format!(
            "{REQUIRED} is the placeholder; type a value, or s to leave it"
        ));
    }
    let Some(d) = p.decision else {
        return Ok(if p.sequence {
            sequence_as_typed(input)
        } else {
            scalar_as_typed(input)
        });
    };
    if d.multiple && input.eq_ignore_ascii_case("none") {
        return Ok("[]".to_string());
    }
    let mut names = Vec::new();
    for part in input.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let option = match part.parse::<usize>() {
            Ok(n) if n >= 1 && n <= d.options.len() => &d.options[n - 1],
            Ok(_) => return Err(format!("{part}: no such option number")),
            Err(_) => d
                .option(part)
                .ok_or_else(|| format!("{part}: not one of {}", d.option_names()))?,
        };
        if !names.contains(&option.name) {
            names.push(option.name.clone());
        }
    }
    match (d.multiple, names.as_slice()) {
        (_, []) => Err("empty".to_string()),
        (false, [one]) => Ok(yaml_scalar(one)),
        (false, _) => Err(format!("{}: one option only", d.id)),
        (true, many) => Ok(format!(
            "[{}]",
            many.iter()
                .map(|n| yaml_scalar(n))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// `s` as the provider typed it (`128`, `true`, `10.10.0.0/24`), double-quoted only where
/// YAML would read a comment or a structure out of it; a flow delimiter anywhere counts,
/// since the value may land inside a flow map (`{ hostSerial: "RACK,01", ... }`).
fn scalar_as_typed(s: &str) -> String {
    let unsafe_start = s.starts_with([
        '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@',
        '`',
    ]);
    if unsafe_start
        || s.contains(" #")
        || s.contains(": ")
        || s.ends_with(':')
        || s.contains([',', '[', ']', '{', '}'])
    {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

/// A whole-sequence answer as a flow sequence: `[a, b]` or `a, b`, each item as typed.
fn sequence_as_typed(s: &str) -> String {
    let inner = s
        .trim()
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or(s);
    let items: Vec<String> = inner
        .split(',')
        .map(str::trim)
        .filter(|i| !i.is_empty())
        .map(scalar_as_typed)
        .collect();
    format!("[{}]", items.join(", "))
}

/// The answer written into `text`: a whole-list value replaces the line's value, any other
/// the `nth` placeholder of the line.
fn write_answer(text: &str, p: &Prompt, nth: usize, value: &str) -> eyre::Result<String> {
    if p.commented {
        pin_line(text, p.line, value)
    } else if p.whole {
        set_value(text, p.line, value)
    } else {
        apply(text, p.line, nth, value)
    }
}

/// The line terminator `l` ends with: `\r\n`, `\n` or nothing, kept when a line is rewritten.
fn line_end(l: &str) -> &str {
    if l.ends_with("\r\n") {
        "\r\n"
    } else if l.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

/// `text` with the commented decision on `line` (`  # dpf: Install   # recommended`)
/// written live as `  dpf: <value>`: the pin the provider chose. The template's note on
/// the line goes with the comment; the option lines above it stay.
fn pin_line(text: &str, line: usize, value: &str) -> eyre::Result<String> {
    let mut out = String::with_capacity(text.len() + value.len());
    let mut done = false;
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if i + 1 != line {
            out.push_str(l);
            continue;
        }
        let key = l
            .strip_prefix("  # ")
            .and_then(|b| b.split_once(':'))
            .map(|(k, _)| k.trim())
            .ok_or_else(|| eyre!("line {line} is not a commented decision"))?;
        let _ = write!(out, "  {key}: {value}{}", line_end(l));
        done = true;
    }
    if !done {
        return Err(eyre!("line {line} is past the end of the file"));
    }
    Ok(out)
}

/// `text` with the `nth` (0-based) `REQUIRED` of `line` (1-based) replaced by `value`.
fn apply(text: &str, line: usize, nth: usize, value: &str) -> eyre::Result<String> {
    let mut out = String::with_capacity(text.len() + value.len());
    let mut done = false;
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if i + 1 == line {
            let (code, comment) =
                crate::sitedef_template::comment_start(l).map_or((l, ""), |p| l.split_at(p));
            let mut seen = 0;
            let mut rest = code;
            let mut pos = 0;
            while let Some(p) = rest.find(REQUIRED) {
                let after = &rest[p + REQUIRED.len()..];
                if crate::sitedef_template::placeholder_starts(&rest[..p])
                    && !crate::sitedef_template::in_quotes(&code[..pos + p])
                    && crate::sitedef_template::placeholder_ends(
                        after,
                        crate::sitedef_template::in_flow(&code[..pos + p]),
                    )
                {
                    if seen == nth {
                        let at = pos + p;
                        out.push_str(&code[..at]);
                        out.push_str(value);
                        out.push_str(&code[at + REQUIRED.len()..]);
                        out.push_str(comment);
                        done = true;
                        break;
                    }
                    seen += 1;
                }
                pos += p + REQUIRED.len();
                rest = after;
            }
            if !done {
                return Err(eyre!("line {line} has no REQUIRED to replace"));
            }
        } else {
            out.push_str(l);
        }
    }
    if !done {
        return Err(eyre!("line {line} is past the end of the file"));
    }
    Ok(out)
}

/// A `key: value` line of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Leaf {
    /// 1-based.
    line: usize,
    path: String,
    /// As written, without the trailing comment.
    value: String,
}

/// Every `key: value` line of the file, in order, by dotted path. Keys that open a
/// mapping, list items and flow maps are not leaves.
fn leaves(text: &str) -> Vec<Leaf> {
    let mut out = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    // The indentation of a block scalar's header: its body, indented deeper, is text.
    let mut block: Option<usize> = None;
    for (i, line) in text.lines().enumerate() {
        if line.trim_start().starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let code = crate::sitedef_template::comment_start(line).map_or(line, |p| &line[..p]);
        let indent = code.len() - code.trim_start().len();
        if let Some(at) = block {
            if indent > at {
                continue;
            }
            block = None;
        }
        stack.retain(|(at, _)| *at < indent);
        let body = code.trim_start();
        if body.starts_with("- ") {
            continue;
        }
        let Some((key, value)) = body.split_once(':') else {
            continue;
        };
        if key.contains(['{', '[', ' ']) {
            continue;
        }
        // A flow map, or a list of them, is not a value the prompt can replace.
        if value.trim_start().starts_with('{')
            || (value.trim_start().starts_with('[')
                && !crate::sitedef_template::is_plain_list(value))
        {
            stack.push((indent, key.to_string()));
            continue;
        }
        let mut path: Vec<&str> = stack.iter().map(|(_, k)| k.as_str()).collect();
        path.push(key);
        // A block scalar (`key: |`) spans lines; it is not a value the prompt can replace.
        let v = value.trim();
        if v.starts_with(['|', '>']) && v.len() <= 3 {
            block = Some(indent);
            stack.push((indent, key.to_string()));
            continue;
        }
        if !value.trim().is_empty() {
            out.push(Leaf {
                line: i + 1,
                path: path.join("."),
                value: value.trim().to_string(),
            });
        }
        stack.push((indent, key.to_string()));
    }
    out
}

/// The last value-bearing leaf before `line`: where `b` goes when nothing was answered
/// in this run yet, the answers of an earlier run being in the file.
fn filled_leaf_before(text: &str, line: usize) -> Option<Leaf> {
    leaves(text)
        .into_iter()
        .rfind(|l| l.line < line && l.value != REQUIRED)
}

/// `text` with the value of the `key: value` on `line` replaced, the comment kept.
fn set_value(text: &str, line: usize, value: &str) -> eyre::Result<String> {
    let mut out = String::with_capacity(text.len() + value.len());
    let mut done = false;
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if i + 1 != line {
            out.push_str(l);
            continue;
        }
        // The line ends as it did (`\n` or `\r\n`); the comment keeps the padding that aligns it.
        let end = line_end(l);
        let body = &l[..l.len() - end.len()];
        let (code, comment) = crate::sitedef_template::comment_start(body)
            .map_or((body, ""), |p| body.split_at(body[..p].trim_end().len()));
        let (key, _) = code
            .split_once(':')
            .ok_or_else(|| eyre!("line {line} is not a key: value line"))?;
        let _ = write!(out, "{key}: {value}{comment}{end}");
        done = true;
    }
    if !done {
        return Err(eyre!("line {line} is past the end of the file"));
    }
    Ok(out)
}

/// One step of a session as `b` undoes it: the text and the skips before it, and the
/// answer it wrote, if any.
type Step = (String, Vec<(usize, String)>, Option<String>);

/// What a session did to the text.
struct Session {
    text: String,
    answered: usize,
    left: usize,
}

/// The prompt loop over every `REQUIRED`, in file order, reading answers from `input`.
/// Enter leaves a value for later, `?` prints the help, `b` returns to the previous key
/// (its answer undone, to be given again), `q` stops the loop. `save` is called with the
/// text after every answer and every undo, so quitting with Ctrl-C loses nothing; the
/// text returned carries every answer given so far.
fn session(
    mut text: String,
    reg: &Register,
    input: &mut impl BufRead,
    out: &mut impl Write,
    width: usize,
    save: &mut dyn FnMut(&str) -> eyre::Result<()>,
) -> eyre::Result<Session> {
    let notes = notes();
    let initial = prompts(&text, reg).len();
    let mut skipped: Vec<(usize, String)> = Vec::new();
    // The text and the skips before each step taken, and the answer the step wrote, so
    // `b` returns to the key before and shows what it had.
    let mut history: Vec<Step> = Vec::new();
    // The answer undone by `b`, shown at the key it returns to; Enter keeps it.
    let mut current: Option<String> = None;
    // A value already in the file that `b` stepped back to, past this run's history: shown
    // with its value, Enter keeps it, a new value replaces it, `b` steps further back.
    let mut revisit: Option<Leaf> = None;
    loop {
        if let Some(leaf) = revisit.clone() {
            let p = prompt_for(&text, leaf.line, leaf.path.clone(), reg);
            write!(out, "{}", render(&p, Some(&leaf.value), width))?;
            out.flush()?;
            let mut answer = String::new();
            if input.read_line(&mut answer)? == 0 {
                writeln!(out)?;
                break;
            }
            match answer.trim() {
                "" | "s" | "S" => revisit = None,
                "?" => write!(out, "{}", help(&p, &notes, width))?,
                "b" | "B" => match filled_leaf_before(&text, leaf.line) {
                    Some(prev) => revisit = Some(prev),
                    None => writeln!(out, "  this is the first key")?,
                },
                "q" | "Q" => break,
                other => match answer_value(&p, other) {
                    Ok(value) => {
                        text = set_value(&text, leaf.line, &value)?;
                        save(&text)?;
                        revisit = None;
                    }
                    Err(why) => writeln!(out, "  not taken: {why}")?,
                },
            }
            continue;
        }
        let all = prompts(&text, reg);
        let Some(p) = all
            .iter()
            .find(|p| !skipped.iter().any(|(l, k)| *l == p.line && *k == p.path))
        else {
            break;
        };
        // Which REQUIRED of its line this is: the ones before it on the same line.
        let nth = all
            .iter()
            .take_while(|q| !(q.line == p.line && q.path == p.path))
            .filter(|q| q.line == p.line)
            .count();
        write!(out, "{}", render(p, current.as_deref(), width))?;
        out.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            writeln!(out)?;
            break;
        }
        let answer = answer.trim();
        match answer {
            // Enter at a key `b` returned to keeps the answer it had; at a decision with a
            // recommendation it takes that; elsewhere, like `s` anywhere, it leaves the key
            // for later (an unpinned decision stays a comment).
            "" | "s" | "S" => match (answer.is_empty(), current.take()) {
                (true, Some(value)) => {
                    history.push((text.clone(), skipped.clone(), Some(value.clone())));
                    text = write_answer(&text, p, nth, &value)?;
                    save(&text)?;
                }
                (true, None) if let Some(value) = default_answer(p) => {
                    history.push((text.clone(), skipped.clone(), Some(value.clone())));
                    text = write_answer(&text, p, nth, &value)?;
                    save(&text)?;
                }
                _ => {
                    current = None;
                    history.push((text.clone(), skipped.clone(), None));
                    skipped.push((p.line, p.path.clone()));
                }
            },
            "?" => {
                write!(out, "{}", help(p, &notes, width))?;
                // Ask the same key again, with the same current answer.
            }
            "b" | "B" => match history.pop() {
                Some((before, skips, had)) => {
                    text = before;
                    skipped = skips;
                    current = had;
                    save(&text)?;
                }
                // Nothing answered in this run: step back through the values the file
                // already has.
                None => {
                    current = None;
                    match filled_leaf_before(&text, p.line) {
                        Some(prev) => revisit = Some(prev),
                        None => writeln!(out, "  this is the first key")?,
                    }
                }
            },
            "q" | "Q" => break,
            _ => match answer_value(p, answer) {
                Ok(value) => {
                    current = None;
                    history.push((text.clone(), skipped.clone(), Some(value.clone())));
                    text = write_answer(&text, p, nth, &value)?;
                    save(&text)?;
                }
                Err(why) => writeln!(out, "  not taken: {why}")?,
            },
        }
    }
    let left = prompts(&text, reg).len();
    Ok(Session {
        text,
        // Never negative, whatever a saved value holds.
        answered: initial.saturating_sub(left),
        left,
    })
}

/// A file written against an older schema, re-templated in place: its values carried into
/// a fresh template, so the keys and register entries it did not mention appear, newly
/// `REQUIRED` ones to be asked. The original is kept beside it first. Only a `REQUIRED` key
/// or a stated decision the rules do not imply, never mentioned by the file, marks it as
/// older: an optional key, a derived decision or an implied one left out is a default, and a
/// file that is not YAML yet, or that mentions everything it must, is left as it is.
fn refresh(
    path: &Path,
    text: String,
    reg: &Register,
    width: usize,
    out: &mut impl Write,
) -> eyre::Result<String> {
    // Read as `--template` reads a file, so a quoted `"REQUIRED"` stays a quoted value.
    let Ok(value) = crate::sitedef_template::carried(&text) else {
        return Ok(text);
    };
    // Read on their own, so a file still carrying `REQUIRED` keeps the decisions it states.
    // A decisions section that does not read is the gate's to report, not a reason to rewrite.
    let Ok(decisions) = crate::sitedef::decisions_of(&value) else {
        return Ok(text);
    };
    if crate::sitedef_template::unmentioned_to_ask(&text, &value, &decisions, reg).is_empty() {
        return Ok(text);
    }
    let lacking = crate::sitedef_template::unmentioned(&text, &value, reg);
    let fresh = crate::sitedef_template::site_def(Some(&value), &decisions, reg);
    let kept = keep_original(path, &text)?;
    write_atomically(path, &fresh)?;
    let mut note = String::new();
    para(
        &mut note,
        0,
        &format!(
            "{}: written against an older schema; re-templated in place with its values kept \
             (comments and layout are the template's; the original is kept as {}), adding {} keys \
             it did not mention: {}",
            path.display(),
            kept.display(),
            lacking.len(),
            lacking.join(", ")
        ),
        width,
    );
    write!(out, "{note}")?;
    Ok(fresh)
}

/// Saves `text`, the file as it is now, beside `path` as `<name>.before-refresh`, then
/// `.1`, `.2` and so on: a name already taken is never overwritten. The copy keeps the
/// original's permissions and is returned.
fn keep_original(path: &Path, text: &str) -> eyre::Result<std::path::PathBuf> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for n in 0..1000 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!(".{n}")
        };
        let copy = path.with_file_name(format!("{name}.before-refresh{suffix}"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&copy) {
            Ok(mut file) => {
                let saved = (|| -> std::io::Result<()> {
                    std::io::Write::write_all(&mut file, text.as_bytes())?;
                    file.sync_all()?;
                    drop(file);
                    if let Ok(meta) = std::fs::metadata(path) {
                        std::fs::set_permissions(&copy, meta.permissions())?;
                    }
                    Ok(())
                })();
                if let Err(e) = saved {
                    let _ = std::fs::remove_file(&copy);
                    return Err(e).wrap_err_with(|| format!("keeping {}", copy.display()));
                }
                return Ok(copy);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).wrap_err_with(|| format!("keeping {}", copy.display())),
        }
    }
    Err(eyre!(
        "{name}.before-refresh and its numbered copies all exist; move them aside first"
    ))
}

/// Writes `text` to a sibling file first and renames it over `path`, so an interrupted or
/// failed write leaves the earlier contents in place; an existing file keeps its
/// permissions.
fn write_atomically(path: &Path, text: &str) -> eyre::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.nico-pre-{}", std::process::id()));
    // Created exclusively: a name already there (a planted link included) fails instead of
    // being followed, and only a file this call created is removed on failure.
    let mut created = false;
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Private until the original's permissions are copied onto it.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        created = true;
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() && created {
        let _ = std::fs::remove_file(&tmp);
    }
    written.wrap_err_with(|| format!("writing {}", path.display()))
}

/// The assumed summary for the text as it stands, `None` when nothing is assumed or the
/// text does not parse yet.
pub(crate) fn assumed_summary(text: &str, reg: &Register, width: usize) -> Option<String> {
    let value: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
    let decisions = crate::sitedef::decisions_of(&value).ok()?;
    let shown = crate::sitedef_template::assumed(&value, &decisions, reg).text(width);
    (!shown.is_empty()).then_some(shown)
}

/// The whole `--fill` pass on a file: the template written first when the file does not
/// exist and the provider says to create it, an older file refreshed, the prompt loop, and the assumed summary. The file is
/// saved after every answer. Validation is a separate step: `nico-pre validate`.
pub(crate) fn run(
    path: &Path,
    reg: &Register,
    width: usize,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> eyre::Result<ExitCode> {
    let text = if path.exists() {
        let text = std::fs::read_to_string(path)
            .wrap_err_with(|| format!("reading {}", path.display()))?;
        refresh(path, text, reg, width, out)?
    } else {
        // A path that does not exist is most often a typo or the wrong directory: ask before
        // starting a blank file, and write nothing unless the answer is yes.
        write!(
            out,
            "{} does not exist. Create it from the template? [y/N] ",
            path.display()
        )?;
        out.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            writeln!(out, "nothing written")?;
            return Ok(ExitCode::ToolFailure);
        }
        let fresh = crate::sitedef_template::site_def(None, &IndexMap::new(), reg);
        write_atomically(path, &fresh)?;
        writeln!(out, "wrote the template to {}", path.display())?;
        fresh
    };
    let count = |text: &str| {
        let all = prompts(text, reg);
        let unpinned = all.iter().filter(|p| p.commented).count();
        (all.len() - unpinned, unpinned)
    };
    let (required, unpinned) = count(&text);
    writeln!(
        out,
        "{}: {required} values marked REQUIRED, {unpinned} decisions unpinned (Enter pins the recommended option, s leaves one to the collaterals)",
        path.display()
    )?;
    let mut save = |t: &str| -> eyre::Result<()> { write_atomically(path, t) };
    let session = session(text, reg, input, out, width, &mut save)?;
    let unpinned = prompts(&session.text, reg)
        .iter()
        .filter(|p| p.commented)
        .count();
    writeln!(
        out,
        "\n{} answered, {} left as REQUIRED, {unpinned} left unpinned; saved {}",
        session.answered,
        session.left - unpinned,
        path.display()
    )?;
    if let Some(summary) = assumed_summary(&session.text, reg, width) {
        write!(out, "\n{summary}")?;
    }
    writeln!(
        out,
        "\nnext: nico-pre validate --site-def {}",
        shell_arg(&path.display().to_string())
    )?;
    Ok(ExitCode::Pass)
}

/// `arg` as one shell word: bare when it holds only characters a shell leaves alone,
/// else single-quoted with each `'` closed, escaped and reopened.
fn shell_arg(arg: &str) -> String {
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// Every notes heading is a register id, each once.
    #[test]
    fn notes_are_headed_by_register_ids() {
        let reg = Register::builtin();
        let notes = notes();
        let headings: Vec<&str> = NOTES
            .lines()
            .filter_map(|l| l.strip_prefix("## "))
            .map(str::trim)
            .collect();
        for id in &headings {
            assert!(reg.get(id).is_some(), "{id}: not a register entry");
        }
        assert_eq!(headings.len(), notes.len(), "a heading repeats");
        assert!(!notes["staging-host"].is_empty());
    }

    /// A fenced code block in a note is printed line by line; prose is re-wrapped.
    #[test]
    fn help_keeps_code_blocks_line_by_line() {
        let reg = Register::builtin();
        let text = crate::sitedef_template::site_def(None, &IndexMap::new(), reg);
        let all = prompts(&text, reg);
        let p = all
            .iter()
            .find(|p| p.path == "decisions.staging-host")
            .unwrap();
        let mut notes = IndexMap::new();
        notes.insert(
            "staging-host",
            "Prose long enough to be wrapped at a narrow width, which this test asks for.\n\n```toml\n[secrets]\nbackends = [\"vault\"]\nwriter = \"vault\"\n```"
                .to_string(),
        );
        let h = help(p, &notes, 40);
        assert!(
            h.contains("    [secrets]\n    backends = [\"vault\"]\n    writer = \"vault\"\n"),
            "{h}"
        );
        assert!(!h.contains("```"), "{h}");
        assert!(
            h.contains("  Prose long enough to be wrapped at a\n"),
            "{h}"
        );
    }

    /// A decision answer by number or name, single or multiple; a scalar as typed, quoted
    /// only where YAML would read a comment or a structure out of it. One case per answer.
    #[test]
    fn answers_are_rendered_as_yaml() {
        struct Case {
            name: &'static str,
            path: &'static str,
            input: &'static str,
            /// The text written, or what the refusal says.
            want: Result<&'static str, &'static str>,
        }
        let cases = [
            Case {
                name: "an option by number",
                path: "decisions.staging-host",
                input: "1",
                want: Ok("Connected"),
            },
            Case {
                name: "an option by name, any case",
                path: "decisions.staging-host",
                input: "air-gapped with a transfer path",
                want: Ok("Air-gapped with a transfer path"),
            },
            Case {
                name: "two options for a one-of",
                path: "decisions.staging-host",
                input: "1, 2",
                want: Err("one option only"),
            },
            Case {
                name: "a number past the options",
                path: "decisions.staging-host",
                input: "9",
                want: Err("no such option"),
            },
            Case {
                name: "none for an any-of",
                path: "decisions.managed-host-boot-paths",
                input: "none",
                want: Ok("[]"),
            },
            Case {
                name: "a plain scalar as typed",
                path: "site.name",
                input: "site1",
                want: Ok("site1"),
            },
            Case {
                name: "a number as typed",
                path: "site.name",
                input: "128",
                want: Ok("128"),
            },
            Case {
                name: "a comma is quoted",
                path: "site.name",
                input: "RACK,01",
                want: Ok("\"RACK,01\""),
            },
            Case {
                name: "a bracket is quoted",
                path: "site.name",
                input: "a[1]",
                want: Ok("\"a[1]\""),
            },
            Case {
                name: "a colon and space is quoted",
                path: "site.name",
                input: "a: b",
                want: Ok("\"a: b\""),
            },
            Case {
                name: "a space and hash is quoted",
                path: "site.name",
                input: "x #y",
                want: Ok("\"x #y\""),
            },
            Case {
                name: "a bracketed sequence as typed",
                path: "network.forgeOverlayPrefixes",
                input: "[10.10.64.0/22]",
                want: Ok("[10.10.64.0/22]"),
            },
            Case {
                name: "an unbracketed sequence is bracketed",
                path: "network.forgeOverlayPrefixes",
                input: "10.10.64.0/22, 10.10.68.0/22",
                want: Ok("[10.10.64.0/22, 10.10.68.0/22]"),
            },
            Case {
                name: "a list key given brackets with spaces",
                path: "network.ntpServers",
                input: "[10.10.0.21, 10.10.0.22]",
                want: Ok("[10.10.0.21, 10.10.0.22]"),
            },
            Case {
                name: "a list key inside a block takes its shape from the sample",
                path: "network.serviceVips.dns",
                input: "10.10.126.195, 10.10.126.196",
                want: Ok("[10.10.126.195, 10.10.126.196]"),
            },
        ];
        let reg = Register::builtin();
        let text = crate::sitedef_template::site_def(None, &IndexMap::new(), reg);
        let all = prompts(&text, reg);
        for c in cases {
            let p = all
                .iter()
                .find(|p| p.path == c.path)
                .unwrap_or_else(|| panic!("{}: no prompt for {}", c.name, c.path));
            match (answer_value(p, c.input), c.want) {
                (Ok(got), Ok(want)) => assert_eq!(got, want, "{}", c.name),
                (Err(got), Err(want)) => assert!(got.contains(want), "{}: {got}", c.name),
                (got, want) => panic!("{}: got {got:?}, wanted {want:?}", c.name),
            }
        }
        let boot = all
            .iter()
            .find(|p| p.path == "decisions.managed-host-boot-paths")
            .unwrap();
        assert!(answer_value(boot, "1").unwrap().starts_with('['));
    }

    /// Whether a key takes a whole sequence is read from the template's sample, and a key's
    /// meaning from the template's own comment.
    #[test]
    fn a_keys_shape_and_meaning_come_from_the_template() {
        let reg = Register::builtin();
        let text = crate::sitedef_template::site_def(None, &IndexMap::new(), reg);
        let all = prompts(&text, reg);
        let by = |path: &str| all.iter().find(|p| p.path == path).unwrap();
        assert!(by("network.forgeOverlayPrefixes").sequence);
        assert!(!by("site.name").sequence);
        assert!(
            by("network.serviceVips.dns").sequence,
            "a key inside a block takes its shape from the sample"
        );
        assert!(
            by("site.name").comment.contains("short name"),
            "{}",
            by("site.name").comment
        );
    }

    /// An older template's `dns: [REQUIRED, REQUIRED]` is one answer, the list, and the items
    /// go inside the brackets it has.
    #[test]
    fn an_older_templates_list_is_answered_whole() {
        let reg = Register::builtin();
        let older = "network:\n  serviceVips:\n    dns: [REQUIRED, REQUIRED]   # two\n";
        let ps = prompts(older, reg);
        assert_eq!(ps.len(), 1, "one answer, the list");
        assert!(ps[0].whole && ps[0].sequence);
        let value = answer_value(&ps[0], "10.1.1.1, 10.1.1.2").unwrap();
        assert_eq!(
            write_answer(older, &ps[0], 0, &value).unwrap(),
            "network:\n  serviceVips:\n    dns: [10.1.1.1, 10.1.1.2]   # two\n"
        );
    }

    /// A `#` inside a quoted value is not a comment: the key after it is still asked.
    #[test]
    fn a_hash_inside_a_quoted_value_is_not_a_comment() {
        let reg = Register::builtin();
        let quoted = "hosts:\n  - { hostSerial: \"RACK #01\", bmc: REQUIRED }\n";
        let qs = prompts(quoted, reg);
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].path, "hosts.bmc");
        assert_eq!(qs[0].comment, "");
        assert_eq!(
            apply(quoted, 2, 0, "10.0.0.5").unwrap(),
            "hosts:\n  - { hostSerial: \"RACK #01\", bmc: 10.0.0.5 }\n"
        );
    }

    /// The schema document's hard-wrapped lines are joined into one item per paragraph or
    /// bullet; a table row or heading stays on its own line.
    #[test]
    fn reflow_joins_wrapped_lines_and_keeps_rows_alone() {
        let text = "## `x`\n\nIntro line one\ncontinues here.\n\n- first item\n  wrapped on.\n- second\n| a | b |\n| c | d |\n";
        assert_eq!(
            reflow(text),
            [
                "## `x`",
                "Intro line one continues here.",
                "- first item wrapped on.",
                "- second",
                "| a | b |",
                "| c | d |",
            ]
        );
        // A continuation that starts with an inline code span or an issue number is joined.
        let text = "- **Stated** entries are: `staging-host`,\n  `build-host`, `dpf`.\n- see\n  #9638 for more\n";
        assert_eq!(
            reflow(text),
            [
                "- **Stated** entries are: `staging-host`, `build-host`, `dpf`.",
                "- see #9638 for more",
            ]
        );
        // Inside a fenced block each line stands alone; text after it starts fresh.
        assert_eq!(
            reflow("text\n```toml\na = 1\nb = 2\n```\nafter\nmore\n"),
            ["text", "```toml", "a = 1", "b = 2", "```", "after more"]
        );
    }

    /// A decision's help is its own notes and source; the schema document's section on
    /// decisions is not appended to it.
    #[test]
    fn a_decisions_help_does_not_repeat_the_decisions_section() {
        let reg = Register::builtin();
        let text = crate::sitedef_template::site_def(None, &IndexMap::new(), reg);
        let all = prompts(&text, reg);
        let p = all
            .iter()
            .find(|p| p.path == "decisions.build-host")
            .unwrap();
        let h = help(p, &notes(), 100);
        assert!(!h.contains("Implication rules"), "{h}");
        assert!(!h.contains("Stated** entries"), "{h}");
        // A key that has no table row still gets its section, joined into whole lines.
        let site = all.iter().find(|p| p.path == "site.name").unwrap();
        assert!(!help(site, &notes(), 100).contains("no more is written"));
    }

    /// A revisit of a list is a list again, not a quoted string, and flow maps are skipped.
    #[test]
    fn a_revisited_list_is_a_list_again() {
        let reg = Register::builtin();
        let filled = "a:\n  dns: [10.1.1.1]\n  rt: { x: 1 }\n  pools: [ { start: 1, end: 2 } ]\n  z: REQUIRED\n";
        let prev = filled_leaf_before(filled, 5).unwrap();
        assert_eq!(prev.path, "a.dns", "flow maps are not revisited");
        let rp = prompt_for(filled, prev.line, prev.path, reg);
        assert!(rp.whole && rp.sequence);
        assert_eq!(
            answer_value(&rp, "10.2.2.2, 10.3.3.3").unwrap(),
            "[10.2.2.2, 10.3.3.3]"
        );
    }

    /// The nth REQUIRED of a line is the one replaced; the comment stays.
    #[test]
    fn apply_replaces_one_required_at_a_time() {
        struct Case {
            name: &'static str,
            text: &'static str,
            line: usize,
            nth: usize,
            /// The text after, or `None` when the call is refused.
            want: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "the second placeholder of a flow map",
                text: "a:\n  - { h: REQUIRED, b: REQUIRED }   # two\n  c: REQUIRED\n",
                line: 2,
                nth: 1,
                want: Some("a:\n  - { h: REQUIRED, b: 10.0.0.1 }   # two\n  c: REQUIRED\n"),
            },
            Case {
                name: "the first once the second is answered",
                text: "a:\n  - { h: REQUIRED, b: 10.0.0.1 }   # two\n  c: REQUIRED\n",
                line: 2,
                nth: 0,
                want: Some("a:\n  - { h: 10.0.0.1, b: 10.0.0.1 }   # two\n  c: REQUIRED\n"),
            },
            Case {
                name: "none left on the line",
                text: "a:\n  - { h: 1, b: 2 }   # two\n  c: REQUIRED\n",
                line: 2,
                nth: 0,
                want: None,
            },
            Case {
                name: "a line past the end",
                text: "a:\n  - { h: REQUIRED, b: REQUIRED }   # two\n",
                line: 9,
                nth: 0,
                want: None,
            },
            Case {
                name: "a value whose tail spells the word is not a placeholder",
                text: "- { hostSerial: NOT_REQUIRED, bmc: REQUIRED }\n",
                line: 1,
                nth: 0,
                want: Some("- { hostSerial: NOT_REQUIRED, bmc: 10.0.0.1 }\n"),
            },
            Case {
                name: "and is not counted: one placeholder, none at index one",
                text: "- { hostSerial: NOT_REQUIRED, bmc: REQUIRED }\n",
                line: 1,
                nth: 1,
                want: None,
            },
            Case {
                name: "a quoted REQUIRED is text, as the scanner reads it",
                text: "- { hostSerial: \"REQUIRED, pending\", bmc: REQUIRED }\n",
                line: 1,
                nth: 0,
                want: Some("- { hostSerial: \"REQUIRED, pending\", bmc: 10.0.0.1 }\n"),
            },
            Case {
                name: "a CRLF line keeps its ending",
                text: "a:\r\n  c: REQUIRED   # note\r\n  d: REQUIRED\r\n",
                line: 3,
                nth: 0,
                want: Some("a:\r\n  c: REQUIRED   # note\r\n  d: 10.0.0.1\r\n"),
            },
        ];
        for c in cases {
            let got = apply(c.text, c.line, c.nth, "10.0.0.1");
            match c.want {
                Some(want) => assert_eq!(got.as_deref().ok(), Some(want), "{}", c.name),
                None => assert!(got.is_err(), "{}: {got:?}", c.name),
            }
        }
    }

    /// A scripted session: text for keys, `b` returns to the previous key showing the
    /// answer it had (Enter keeps it, anything else replaces it), Enter elsewhere skips,
    /// `?` prints help and asks again, `q` stops; the answers are in the text, the rest
    /// still REQUIRED, and every step is saved as it is taken.
    #[test]
    fn a_session_answers_in_file_order() {
        let reg = Register::builtin();
        let text = crate::sitedef_template::site_def(None, &IndexMap::new(), reg);
        let before = prompts(&text, reg);
        assert_eq!(before[0].path, "site.name");
        // The first `b` steps back to `schemaVersion: 1`, the only value before site.name;
        // Enter keeps it; the next `b` from there is the first key.
        let mut input = Cursor::new("b\nb\n\nsite0\nb\n\nb\nsite1\n?\n\nb\n\ndc1.example\nq\n");
        let mut out = Vec::new();
        let mut saves: Vec<String> = Vec::new();
        let s = session(text, reg, &mut input, &mut out, 100, &mut |t: &str| {
            saves.push(t.to_string());
            Ok(())
        })
        .unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("this is the first key"), "{printed}");
        assert!(
            printed.contains("schemaVersion (line 5)\n  current answer: 1   (Enter keeps it)"),
            "{printed}"
        );
        assert!(s.text.contains("schemaVersion: 1\n"), "kept: {}", s.text);
        assert_eq!(s.answered, 2, "{printed}");
        assert_eq!(s.left, before.len() - 2);
        assert!(
            s.text.contains("  name: site1   #"),
            "site0 undone: {}",
            s.text
        );
        assert!(s.text.contains("  datacenter: REQUIRED"), "skipped, twice");
        assert!(s.text.contains("  dnsZone: dc1.example   #"), "{}", s.text);
        assert!(
            printed.contains("## `site`") || printed.contains("`datacenter`"),
            "{printed}"
        );
        assert_eq!(
            printed.matches("site.datacenter (line").count(),
            5,
            "asked after site0, after site0 kept, after site1, after ?, and after the b that undid its skip"
        );
        assert_eq!(printed.matches("site.name (line").count(), 4, "{printed}");
        assert_eq!(
            printed
                .matches("current answer: site0   (Enter keeps it)")
                .count(),
            2,
            "shown at both returns to site.name: {printed}"
        );
        assert!(
            !printed.contains("current answer: REQUIRED"),
            "a return to a skipped key shows no answer"
        );
        // Saved after site0, its undo, site0 kept, its undo, site1, the undone skip and
        // dc1.example: Ctrl-C loses nothing.
        assert_eq!(saves.len(), 7, "{saves:#?}");
        assert!(saves[0].contains("name: site0"));
        assert!(saves[1].contains("name: REQUIRED"));
        assert!(saves[2].contains("name: site0"), "kept with Enter");
        assert_eq!(saves[6], s.text);
    }

    /// Every decision is asked, the derived ones the template carries as comments included:
    /// Enter pins the recommended option (writing the line live), `s` leaves one as the
    /// comment it was, and a stated decision takes its recommendation on Enter while a site
    /// fact, which has none, is left for later.
    #[test]
    fn unpinned_decisions_are_asked_and_enter_pins_the_recommendation() {
        let reg = Register::builtin();
        let text = "site:\n  name: REQUIRED   # the site\ndecisions:\n  staging-host: REQUIRED\n  build-host: REQUIRED\n  # one of: Install, Skip\n  # dpf: Install   # recommended\n  # smn: SMN on the control-plane DPU   # recommended\n".to_string();
        let all = prompts(&text, reg);
        let paths: Vec<&str> = all.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "site.name",
                "decisions.staging-host",
                "decisions.build-host",
                "decisions.dpf",
                "decisions.smn"
            ]
        );
        assert!(all[3].commented && all[4].commented && !all[2].commented);
        assert_eq!(default_answer(&all[2]).as_deref(), Some("\"Yes\""));
        assert_eq!(default_answer(&all[3]).as_deref(), Some("Install"));
        assert_eq!(default_answer(&all[1]), None, "no recommendation");
        let mut input = Cursor::new("\n\n\n\ns\n");
        let mut out = Vec::new();
        let s = session(text, reg, &mut input, &mut out, 100, &mut |_: &str| Ok(())).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("Enter leaves it for later"), "{printed}");
        assert!(printed.contains("Enter takes \"Yes\""), "{printed}");
        assert!(printed.contains("Enter pins Install"), "{printed}");
        assert!(printed.contains("Not pinned: validate reads"), "{printed}");
        assert_eq!(
            s.text,
            "site:\n  name: REQUIRED   # the site\ndecisions:\n  staging-host: REQUIRED\n  build-host: \"Yes\"\n  # one of: Install, Skip\n  dpf: Install\n  # smn: SMN on the control-plane DPU   # recommended\n"
        );
        assert_eq!((s.answered, s.left), (2, 3));
        // `b` after a pin undoes it: the comment is back, to be answered again.
        let mut input = Cursor::new("s\ns\ns\n\nb\nq\n");
        let mut out = Vec::new();
        let text = "decisions:\n  staging-host: REQUIRED\n  build-host: REQUIRED\n  # dpf: Install   # recommended\n".to_string();
        let s = session(
            text.clone(),
            reg,
            &mut input,
            &mut out,
            100,
            &mut |_: &str| Ok(()),
        )
        .unwrap();
        assert_eq!(s.text, text, "{}", String::from_utf8(out).unwrap());
    }

    /// A decision comment is a decision only under `decisions`: the same text under another
    /// key is a comment, so Enter never writes `dpf: Install` under `site`. A decision the
    /// file already states as a live key is not asked again, however its comment is left.
    #[test]
    fn a_decision_comment_counts_only_under_decisions() {
        let reg = Register::builtin();
        for (text, paths) in [
            (
                "decisions:\n  dpf: Skip\n  # dpf: Install   # recommended\n",
                vec![],
            ),
            (
                "decisions:\n  # dpf: Install   # recommended\n  \"dpf\": Skip\n",
                vec![],
            ),
            (
                "decisions:\n  dpf: Skip\n  # smn: SMN on the control-plane DPU   # recommended\n",
                vec!["decisions.smn"],
            ),
            (
                "site:\n  name: site1\n  # dpf: Install   # recommended\n",
                vec![],
            ),
            (
                "decisions:\n  # dpf: Install   # recommended\n",
                vec!["decisions.dpf"],
            ),
            (
                "site:\n  # dpf: Install   # recommended\ndecisions:\n  # smn: SMN on the control-plane DPU   # recommended\nnetwork:\n  # dpf: Install   # recommended\n",
                vec!["decisions.smn"],
            ),
        ] {
            let found: Vec<String> = unpinned(text, reg).into_iter().map(|p| p.path).collect();
            assert_eq!(found, paths, "{text}");
        }
    }

    /// The placeholder is no answer, at a first pass or at a revisit: it is refused, nothing
    /// is written, and the summary's count is the answers given.
    #[test]
    fn the_placeholder_is_not_an_answer() {
        let reg = Register::builtin();
        let text = "site:\n  name: site1   # the name\n  datacenter: REQUIRED   # dc\n";
        // `b` opens the name as a revisit; REQUIRED is refused there and again at its own key.
        let mut input = Cursor::new("b\nREQUIRED\nq\n");
        let mut out = Vec::new();
        let s = session(
            text.to_string(),
            reg,
            &mut input,
            &mut out,
            100,
            &mut |_: &str| Ok(()),
        )
        .unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("not taken: REQUIRED is the placeholder"),
            "{printed}"
        );
        assert_eq!(s.text, text);
        assert_eq!((s.answered, s.left), (0, 1));
    }

    /// The command printed at the end is one shell word per argument: a path with a space or
    /// a quote is quoted, an ordinary one is left bare.
    #[test]
    fn the_printed_path_is_one_shell_word() {
        for (arg, shown) in [
            ("site-def.yaml", "site-def.yaml"),
            ("/tmp/site-1/site_def.yaml", "/tmp/site-1/site_def.yaml"),
            ("site configs/site-def.yaml", "'site configs/site-def.yaml'"),
            ("it's.yaml", r"'it'\''s.yaml'"),
            ("a$b.yaml", "'a$b.yaml'"),
            ("", "''"),
        ] {
            assert_eq!(shell_arg(arg), shown, "{arg:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site configs").join("site-def.yaml");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, include_str!("../examples/site-def.yaml")).unwrap();
        let mut input = Cursor::new("q\n");
        let mut out = Vec::new();
        run(&path, Register::builtin(), 100, &mut input, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains(&format!("validate --site-def '{}'\n", path.display())),
            "{printed}"
        );
    }

    /// A complete file for a site another tool deploys has no `setup.env`, and that is not
    /// an older schema: `--fill` leaves it as it is. The same file for setup.sh, which needs
    /// the variables, is re-templated.
    #[test]
    fn another_deployers_file_without_setup_env_is_not_refreshed() {
        let complete = include_str!("../examples/site-def.yaml");
        let mut in_env = false;
        let without_env: String = complete
            .lines()
            .filter(|l| {
                if l.starts_with("  env:") {
                    in_env = true;
                    return false;
                }
                if in_env && l.starts_with("    ") {
                    return false;
                }
                in_env = false;
                true
            })
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(
            !without_env.contains("NICO_IMAGE_REGISTRY"),
            "{without_env}"
        );
        let reg = Register::builtin();
        for (command, refreshed) in [("make deploy", false), ("./setup.sh -y", true)] {
            let text: String = without_env
                .lines()
                .map(|l| {
                    if l.starts_with("  command:") {
                        format!("  command: {command}\n")
                    } else {
                        format!("{l}\n")
                    }
                })
                .collect();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("site-def.yaml");
            std::fs::write(&path, &text).unwrap();
            let mut input = Cursor::new("q\n");
            let mut out = Vec::new();
            run(&path, reg, 100, &mut input, &mut out).unwrap();
            let printed = String::from_utf8(out).unwrap();
            assert_eq!(
                printed.contains("re-templated"),
                refreshed,
                "{command}: {printed}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap() == text,
                !refreshed,
                "{command}"
            );
        }
    }

    /// A file partly filled in an earlier run: `b` at the first REQUIRED steps back through
    /// the values the file has, Enter keeps one, a new value replaces it, and `b` again goes
    /// further back until the first key.
    #[test]
    fn b_steps_back_into_an_earlier_runs_answers() {
        let reg = Register::builtin();
        let text =
            "schemaVersion: 1\nsite:\n  name: site1   # the name\n  datacenter: REQUIRED   # dc\n";
        let mut input = Cursor::new("b\n\nb\nsite9\nb\nb\nb\nq\n");
        let mut out = Vec::new();
        let mut saves = 0;
        let s = session(
            text.to_string(),
            reg,
            &mut input,
            &mut out,
            100,
            &mut |_| {
                saves += 1;
                Ok(())
            },
        )
        .unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("site.name (line 3)\n  current answer: site1"),
            "{printed}"
        );
        assert!(
            printed.contains("site.name (line 3)\n  current answer: site9"),
            "{printed}"
        );
        assert!(
            printed.contains("schemaVersion (line 1)\n  current answer: 1"),
            "{printed}"
        );
        assert!(printed.contains("this is the first key"), "{printed}");
        assert!(
            s.text.contains("  name: site9   # the name\n"),
            "{}",
            s.text
        );
        assert!(s.text.contains("  datacenter: REQUIRED"), "never answered");
        assert_eq!(saves, 1, "one replacement saved");
        assert_eq!(s.answered, 0);
        assert_eq!(
            leaves(text),
            vec![
                Leaf {
                    line: 1,
                    path: "schemaVersion".into(),
                    value: "1".into()
                },
                Leaf {
                    line: 3,
                    path: "site.name".into(),
                    value: "site1".into()
                },
                Leaf {
                    line: 4,
                    path: "site.datacenter".into(),
                    value: REQUIRED.into()
                },
            ]
        );
    }

    /// Long option texts wrap within the width, continuation lines indented under the text.
    #[test]
    fn prompts_wrap_within_the_width() {
        let reg = Register::builtin();
        let text = crate::sitedef_template::site_def(None, &IndexMap::new(), reg);
        let all = prompts(&text, reg);
        let boot = all
            .iter()
            .find(|p| p.path == "decisions.managed-host-boot-paths")
            .unwrap();
        let printed = render(boot, None, 80);
        let long: Vec<&str> = printed.lines().filter(|l| l.chars().count() > 80).collect();
        assert!(long.is_empty(), "{long:#?}");
        assert!(
            printed.lines().filter(|l| l.starts_with("      ")).count() > 8,
            "option texts continue indented: {printed}"
        );
        assert!(printed.ends_with("saved\n> "), "{printed}");
        let helped = help(boot, &notes(), 80);
        assert!(helped.lines().all(|l| l.chars().count() <= 80), "{helped}");
    }

    /// A leaf's value is replaced with the comment kept; mappings are not leaves.
    /// A block scalar and its body are not leaves, so `b` never lands on a header whose
    /// replacement would leave the body behind.
    #[test]
    fn block_scalars_are_not_leaves() {
        let text = "a: |\n  one\n  two: x\nb: 1\nc: REQUIRED\n";
        let paths: Vec<String> = leaves(text).into_iter().map(|l| l.path).collect();
        assert_eq!(paths, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(
            filled_leaf_before(text, 5).map(|l| l.path),
            Some("b".to_string())
        );
        assert!(filled_leaf_before(text, 4).is_none());
    }

    #[test]
    fn leaves_are_the_key_value_lines() {
        let text =
            "site:\n  name: site1   # the name\n  datacenter: dc1\nnetwork:\n  pathMtu: 9000\n";
        assert_eq!(
            leaves(text)
                .iter()
                .map(|l| l.path.as_str())
                .collect::<Vec<_>>(),
            ["site.name", "site.datacenter", "network.pathMtu"],
            "a mapping is not a leaf"
        );
    }

    /// `set_value` and `pin_line` keep the comment, its padding and the line's own ending.
    #[test]
    fn a_rewritten_line_keeps_its_comment_and_ending() {
        let text =
            "site:\n  name: site1   # the name\n  datacenter: dc1\nnetwork:\n  pathMtu: 9000\n";
        let crlf = "site:\r\n  name: REQUIRED   # the name\r\n  datacenter: REQUIRED\r\n";
        let pinned = "a:\n  # dpf: Install   # recommended\n";
        let pinned_crlf = "a:\r\n  # dpf: Install   # recommended\r\n";
        let cases: [(&str, eyre::Result<String>, &str); 7] = [
            (
                "a value with a comment",
                set_value(text, 2, "site2"),
                "site:\n  name: site2   # the name\n  datacenter: dc1\nnetwork:\n  pathMtu: 9000\n",
            ),
            (
                "a value without one, last line",
                set_value(text, 5, "1500"),
                "site:\n  name: site1   # the name\n  datacenter: dc1\nnetwork:\n  pathMtu: 1500\n",
            ),
            (
                "a CRLF value with a comment",
                set_value(crlf, 2, "site2"),
                "site:\r\n  name: site2   # the name\r\n  datacenter: REQUIRED\r\n",
            ),
            (
                "a CRLF value without one",
                set_value(crlf, 3, "dc1"),
                "site:\r\n  name: REQUIRED   # the name\r\n  datacenter: dc1\r\n",
            ),
            (
                "no ending on the last line",
                set_value("a: REQUIRED", 1, "x"),
                "a: x",
            ),
            (
                "a pinned decision",
                pin_line(pinned, 2, "Install"),
                "a:\n  dpf: Install\n",
            ),
            (
                "a pinned decision, CRLF",
                pin_line(pinned_crlf, 2, "Install"),
                "a:\r\n  dpf: Install\r\n",
            ),
        ];
        for (name, got, want) in cases {
            assert_eq!(got.unwrap(), want, "{name}");
        }
    }

    /// A file from an older schema is re-templated on entry: the register entries it never
    /// mentioned appear, its values stay, and the assumed summary names what it leaves to
    /// defaults and rules.
    #[test]
    fn run_refreshes_an_older_file_and_lists_the_assumed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site-def.yaml");
        let reg = Register::builtin();
        // The root stated decision dropped from the file: never implied, so the fresh
        // template asks for it again. A value left REQUIRED keeps the file from parsing as
        // a whole; its decisions are still carried over.
        let old = include_str!("../examples/site-def.yaml")
            .replace("\n  staging-host: Air-gapped with a transfer path\n", "\n")
            .replace("  name: site1\n", "  name: REQUIRED\n")
            .replace(
                "description: first NICo site in dc1",
                "description: \"REQUIRED\"",
            )
            .replace("results: ./results ", "results: ./site-results ");
        assert!(old.contains("results: ./site-results"));
        std::fs::write(&path, &old).unwrap();
        assert!(old.contains("optional-components: [REST group]"));
        let mut input = Cursor::new("q\n\n");
        let mut out = Vec::new();
        run(&path, reg, 100, &mut input, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("re-templated in place"), "{printed}");
        assert!(printed.contains("decisions.api-listen-mode"), "{printed}");
        // The original is kept, untouched, beside the rewritten file, and named in the note.
        let kept = dir.path().join("site-def.yaml.before-refresh");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), old);
        assert!(
            printed.contains("site-def.yaml.before-refresh"),
            "{printed}"
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("optional-components: [REST group]"),
            "values kept: {saved}"
        );
        assert!(
            saved.contains("results: ./site-results"),
            "a results path of the site's own is kept: {saved}"
        );
        assert!(
            saved.contains("api-listen-mode"),
            "new entry mentioned: {saved}"
        );
        assert!(
            saved.contains("description: \"REQUIRED\""),
            "a quoted REQUIRED stays a quoted value: {saved}"
        );
        assert!(
            saved.contains("staging-host: REQUIRED"),
            "a stated entry left out is asked: {saved}"
        );
        assert!(printed.contains("Assumed, not failures:"), "{printed}");
        assert!(
            !printed.contains("Derived decisions"),
            "unpinned derived decisions are the config step's: {printed}"
        );
    }

    /// A complete file that leaves out only optional keys and derived decisions is not an
    /// older one: `--fill` leaves it byte for byte as it is and writes no copy. A file that
    /// is older again keeps each earlier copy.
    #[test]
    fn run_does_not_rewrite_a_complete_file_and_never_overwrites_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site-def.yaml");
        let reg = Register::builtin();
        let complete = include_str!("../examples/site-def.yaml");
        std::fs::write(&path, complete).unwrap();
        let mut input = Cursor::new("q\n");
        let mut out = Vec::new();
        run(&path, reg, 100, &mut input, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains("re-templated"), "{printed}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), complete);
        assert!(!dir.path().join("site-def.yaml.before-refresh").exists());

        // The comment for a decision the rules imply is optional: a file that deleted it is
        // still complete, and is left as it is.
        let tidied: String = complete
            .lines()
            .filter(|l| !l.contains("# external-registry-access:"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_ne!(tidied, complete);
        std::fs::write(&path, &tidied).unwrap();
        let mut input = Cursor::new("q\n");
        let mut out = Vec::new();
        run(&path, reg, 100, &mut input, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains("re-templated"), "{printed}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), tidied);
        assert!(!dir.path().join("site-def.yaml.before-refresh").exists());

        // Older twice: the second copy takes the next free name.
        let older = complete.replace("\n  staging-host: Air-gapped with a transfer path\n", "\n");
        for expected in [
            "site-def.yaml.before-refresh",
            "site-def.yaml.before-refresh.1",
        ] {
            std::fs::write(&path, &older).unwrap();
            let mut input = Cursor::new("q\n");
            let mut out = Vec::new();
            run(&path, reg, 100, &mut input, &mut out).unwrap();
            assert_eq!(
                std::fs::read_to_string(dir.path().join(expected)).unwrap(),
                older,
                "{expected}"
            );
        }
    }

    /// A file whose `controlPlaneOob` is a list of several segments is refreshed with its
    /// entries intact, and the fresh template it is carried into keeps them too.
    #[test]
    fn a_control_plane_oob_list_survives_a_refresh_and_a_carry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site-def.yaml");
        let example = include_str!("../examples/site-def.yaml");
        let listed = example.replacen(
            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]",
            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.249.48/28, gateway: 10.10.249.62, mtu: 1500 }]",
            1,
        );
        assert_ne!(listed, example, "splice target missing");
        std::fs::write(&path, &listed).unwrap();
        // Everything is answered already: the refresh asks nothing and leaves the list as written.
        let mut out = Vec::new();
        let code = run(
            &path,
            Register::builtin(),
            100,
            &mut Cursor::new("q\n"),
            &mut out,
        )
        .unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert_eq!(code, ExitCode::Pass, "{printed}");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("10.10.248.48/28") && saved.contains("10.10.249.48/28"),
            "{saved}"
        );
        let sd = crate::sitedef::parse(&saved).expect("the refreshed file still parses");
        assert_eq!(sd.network.segments.control_plane_oob.len(), 2);

        // Carried into a fresh template, the list stays a list.
        let existing: serde_yaml::Value = serde_yaml::from_str(&listed).expect("yaml");
        let decisions = crate::sitedef::parse(&listed).expect("parses").decisions;
        let carried =
            crate::sitedef_template::site_def(Some(&existing), &decisions, Register::builtin());
        let sd = crate::sitedef::parse(&carried).expect("the carried template parses");
        assert_eq!(sd.network.segments.control_plane_oob.len(), 2);
    }

    /// A whole pass on a fresh file: the template is written, the answers land, the file
    /// is saved, and validation is left to `validate`.
    #[test]
    fn run_writes_the_template_and_fills() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site-def.yaml");
        let reg = Register::builtin();
        let mut input = Cursor::new("y\nsite1\nq\n");
        let mut out = Vec::new();
        let code = run(&path, reg, 100, &mut input, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert_eq!(code, ExitCode::Pass, "{printed}");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("  name: site1   #"), "{saved}");
        assert!(
            printed.contains("site-def.yaml does not exist. Create it from the template? [y/N]"),
            "{printed}"
        );
        assert!(printed.contains("wrote the template"), "{printed}");
        // Saves go through a sibling file renamed into place: none is left behind.
        let siblings: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, vec!["site-def.yaml".to_string()], "{siblings:?}");
        assert!(printed.contains("1 answered"), "{printed}");
        assert!(!printed.contains("sitedef."), "no gate rows: {printed}");
        assert!(
            printed.contains("next: nico-pre validate --site-def"),
            "{printed}"
        );
    }

    /// A path that does not exist is a file the provider may have mistyped: unless the answer
    /// is yes, nothing is written and the exit is a tool failure; `y` and `yes`, in any case,
    /// go on to write the template.
    #[test]
    fn a_missing_file_is_created_only_when_asked_for() {
        let reg = Register::builtin();
        for (answer, creates) in [
            ("", false),
            ("\n", false),
            ("n\n", false),
            ("no\n", false),
            ("maybe\n", false),
            ("y\n", true),
            ("Y\n", true),
            ("yes\n", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("site-def.yaml");
            let mut input = Cursor::new(format!("{answer}q\n"));
            let mut out = Vec::new();
            let code = run(&path, reg, 100, &mut input, &mut out).unwrap();
            let printed = String::from_utf8(out).unwrap();
            assert_eq!(path.exists(), creates, "{answer:?}: {printed}");
            if creates {
                assert_eq!(code, ExitCode::Pass, "{answer:?}: {printed}");
            } else {
                assert_eq!(code, ExitCode::ToolFailure, "{answer:?}: {printed}");
                assert!(printed.contains("nothing written"), "{answer:?}: {printed}");
                let left = std::fs::read_dir(dir.path()).unwrap().count();
                assert_eq!(left, 0, "{answer:?}: the directory must stay empty");
            }
        }
    }
}
