//! Hash-anchored edits ("hashline", after oh-my-pi), for `edit_mode = "hashline"`.
//!
//! `read_file` tags every line as `12:a3f` (line number, short hash of the
//! line). The model edits by naming those anchors instead of copying the old
//! text back, so:
//! - it writes only the new lines (fewer output tokens);
//! - it can't miss on whitespace, which is where str_replace edits fail
//!   most, especially with small local models;
//! - an anchor whose line changed since it was read is refused before
//!   anything is written, with the current lines and fresh anchors.
//!
//! Every anchor in one call refers to the file as last read. The edits are
//! checked together, then applied bottom-up, so they don't shift each other.
//!
//! Whether this beats str_replace is a per-model question, settled with the
//! bench (`dibber --bench ... --edit-mode hashline`), not assumed.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::fs::{LOSSY_NOTE, read_lossy};
use super::{Tool, ToolCtx, ToolResult, arg_str};

/// Lines of context shown around a changed region, or a stale anchor.
const CONTEXT: usize = 2;

/// A line's short hash: 3 hex digits of FNV-1a over the line without its
/// trailing whitespace (so a stray `\r` or space doesn't make it stale).
pub fn hash(line: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in line.trim_end().bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    format!("{:03x}", (h ^ (h >> 12)) & 0xfff)
}

/// `n:hash` for line `n` (1-based).
pub fn anchor(n: usize, line: &str) -> String {
    format!("{n}:{}", hash(line))
}

/// Lines `from..=to` (1-based, clamped), each as `anchor<TAB>line`.
pub fn tagged(lines: &[&str], from: usize, to: usize) -> String {
    let to = to.min(lines.len());
    let mut out = String::new();
    for n in from.max(1)..=to {
        let line = lines[n - 1].trim_end_matches('\r');
        out.push_str(&format!("{}\t{line}\n", anchor(n, line)));
    }
    out
}

/// A parsed anchor. The model may paste more than `12:a3f` (the tab and the
/// line after it); only the leading `number:hex` counts.
#[derive(Debug, Clone, PartialEq)]
struct Anchor {
    line: usize,
    hash: String,
}

fn parse_anchor(s: &str) -> Result<Anchor> {
    let s = s.trim();
    let (n, rest) = s.split_once(':').unwrap_or((s, ""));
    let line = n
        .trim()
        .parse::<usize>()
        .map_err(|_| anyhow::anyhow!("anchor {s:?} should look like 12:a3f (a line number and hash from read_file)"))?;
    let hash: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
    Ok(Anchor { line, hash: hash.to_ascii_lowercase() })
}

/// One edit: replace lines `start..=end` with `text`, or insert `text` after
/// line `after` (0 = the top of the file).
#[derive(Debug)]
enum Op {
    Replace { start: Anchor, end: Anchor, text: String },
    Insert { after: Anchor, text: String },
}

impl Op {
    /// The lines it replaces, as a 0-based half-open range.
    fn span(&self) -> (usize, usize) {
        match self {
            Op::Replace { start, end, .. } => (start.line - 1, end.line),
            Op::Insert { after, .. } => (after.line, after.line),
        }
    }
    fn text(&self) -> &str {
        match self {
            Op::Replace { text, .. } | Op::Insert { text, .. } => text,
        }
    }
}

fn parse_ops(args: &Value) -> Result<Vec<Op>> {
    let Some(edits) = args.get("edits").and_then(Value::as_array) else {
        bail!("missing `edits`: a list of {{start, end?, text}} or {{after, text}}");
    };
    if edits.is_empty() {
        bail!("`edits` is empty");
    }
    let mut ops = vec![];
    for (i, e) in edits.iter().enumerate() {
        let get = |k: &str| e.get(k).and_then(Value::as_str);
        let text = get("text").unwrap_or("").to_string();
        let op = match (get("start"), get("after")) {
            (Some(s), None) => {
                let start = parse_anchor(s)?;
                let end = match get("end") {
                    Some(x) => parse_anchor(x)?,
                    None => start.clone(),
                };
                if start.line == 0 || end.line < start.line {
                    bail!("edit {}: `end` ({}) is before `start` ({})", i + 1, end.line, start.line);
                }
                Op::Replace { start, end, text }
            }
            (None, Some(a)) => {
                let after = if a.trim() == "0" || a.trim() == "0:" {
                    Anchor { line: 0, hash: String::new() }
                } else {
                    parse_anchor(a)?
                };
                if text.is_empty() {
                    bail!("edit {}: inserting needs `text`", i + 1);
                }
                Op::Insert { after, text }
            }
            _ => bail!("edit {}: give either `start` (and optionally `end`) or `after`", i + 1),
        };
        ops.push(op);
    }
    Ok(ops)
}

/// Why an anchor doesn't match the file as it is now, with the current lines
/// around it and their fresh anchors, so the model can retry without a re-read.
fn check(a: &Anchor, lines: &[&str]) -> Option<String> {
    if a.line == 0 && a.hash.is_empty() {
        return None;
    }
    if a.line > lines.len() {
        return Some(format!("line {} is past the end of the file ({} lines)", a.line, lines.len()));
    }
    let now = hash(lines[a.line - 1]);
    if now == a.hash {
        return None;
    }
    Some(format!(
        "line {} changed since you read it ({}:{} is now {}:{now}). The lines there now:\n{}",
        a.line,
        a.line,
        a.hash,
        a.line,
        tagged(lines, a.line.saturating_sub(CONTEXT), a.line + CONTEXT)
    ))
}

/// Apply `ops` to `text`. Returns the new text and the changed regions as
/// 0-based half-open line ranges in the new text.
fn apply(text: &str, ops: &[Op]) -> Result<(String, Vec<(usize, usize)>)> {
    let crlf = text.contains("\r\n");
    let eol = if crlf { "\r\n" } else { "\n" };
    let ends_with_eol = text.ends_with('\n') || text.is_empty();
    let lines: Vec<&str> = text.lines().collect();

    let stale: Vec<String> = ops
        .iter()
        .flat_map(|op| match op {
            Op::Replace { start, end, .. } => vec![check(start, &lines), check(end, &lines)],
            Op::Insert { after, .. } => vec![check(after, &lines)],
        })
        .flatten()
        .collect();
    if !stale.is_empty() {
        bail!("nothing was changed: {}", stale.join("\n"));
    }

    let mut order: Vec<usize> = (0..ops.len()).collect();
    order.sort_by_key(|&i| ops[i].span());
    for w in order.windows(2) {
        let (a, b) = (ops[w[0]].span(), ops[w[1]].span());
        // Two inserts at one spot are ambiguous; a replace may touch an insert's line.
        if b.0 < a.1 || (a == b && a.0 == a.1) {
            bail!("nothing was changed: edits {} and {} overlap; merge them into one", w[0] + 1, w[1] + 1);
        }
    }

    let mut out: Vec<String> = lines.iter().map(|l| l.trim_end_matches('\r').to_string()).collect();
    // Bottom-up, so earlier spans keep their line numbers.
    for &i in order.iter().rev() {
        let (from, to) = ops[i].span();
        let new: Vec<String> = ops[i].text().lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
        out.splice(from..to, new);
    }
    // Where each edit landed in the new text, top-down.
    let mut regions = vec![];
    let mut shift: isize = 0;
    for &i in &order {
        let (from, to) = ops[i].span();
        let added = ops[i].text().lines().count();
        let start = (from as isize + shift) as usize;
        regions.push((start, start + added));
        shift += added as isize - (to - from) as isize;
    }
    let mut s = out.join(eol);
    if ends_with_eol && !out.is_empty() {
        s.push_str(eol);
    }
    Ok((s, regions))
}

/// The changed regions with a little context, each line with its new anchor.
fn show(text: &str, regions: &[(usize, usize)]) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    let mut shown_to = 0;
    for &(from, to) in regions {
        let a = (from + 1).saturating_sub(CONTEXT).max(shown_to + 1);
        let b = (to + CONTEXT).min(lines.len());
        if a > b {
            continue;
        }
        if shown_to > 0 && a > shown_to + 1 {
            out.push_str("...\n");
        }
        out.push_str(&tagged(&lines, a, b));
        shown_to = b;
    }
    if out.is_empty() { "(the file is now empty)\n".into() } else { out }
}

/// `edit_file` in hashline mode.
pub struct EditLines;
impl Tool for EditLines {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Change a file by line anchors from read_file (`12:a3f`). Each edit is either \
         {start, end, text}: replace lines start..end (inclusive; omit end for one line; \
         empty text deletes them), or {after, text}: insert after that line (after \"0\" \
         = the top of the file). Give whole lines with their indentation. All anchors \
         refer to the file as you last read it. The reply shows the changed lines with \
         their new anchors; use those for the next edit instead of re-reading."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string"},
            "edits":{"type":"array","items":{"type":"object","properties":{
                "start":{"type":"string","description":"first line to replace, e.g. 12:a3f"},
                "end":{"type":"string","description":"last line to replace (default: start)"},
                "after":{"type":"string","description":"insert after this line instead, e.g. 12:a3f, or 0"},
                "text":{"type":"string","description":"the new lines"}
            }}}
        },"required":["path","edits"]})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let path = ctx.resolve(&arg_str(&args, "path")?)?;
        let ops = parse_ops(&args)?;
        let (text, lossy) = if Path::new(&path).exists() { read_lossy(&path)? } else { (String::new(), false) };
        let (edited, regions) = apply(&text, &ops)?;
        std::fs::write(&path, &edited)?;
        let note = if lossy { format!(" ({LOSSY_NOTE})") } else { String::new() };
        Ok(ctx.after_edit(&path, format!("edited{note}. The changed lines now:\n{}", show(&edited, &regions))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(v: Value) -> Vec<Op> {
        parse_ops(&json!({ "edits": v })).unwrap()
    }
    fn a(n: usize, text: &str) -> String {
        let lines: Vec<&str> = text.lines().collect();
        anchor(n, lines[n - 1])
    }

    #[test]
    fn hash_ignores_trailing_whitespace_only() {
        assert_eq!(hash("let x = 1;"), hash("let x = 1;\r"));
        assert_eq!(hash("let x = 1;"), hash("let x = 1;  "));
        assert_ne!(hash("let x = 1;"), hash("  let x = 1;"));
        assert_eq!(hash("x").len(), 3);
    }

    #[test]
    fn anchors_parse_leniently() {
        assert_eq!(parse_anchor("12:A3F\tlet x").unwrap(), Anchor { line: 12, hash: "a3f".into() });
        assert_eq!(parse_anchor(" 7:0b1 ").unwrap(), Anchor { line: 7, hash: "0b1".into() });
        assert!(parse_anchor("abc").is_err());
    }

    #[test]
    fn replace_insert_and_delete_in_one_call() {
        let text = "one\ntwo\nthree\nfour\n";
        let (out, regions) = apply(
            text,
            &ops(json!([
                {"start": a(2, text), "text": "TWO\nTWO-B"},
                {"after": "0", "text": "zero"},
                {"start": a(4, text), "end": a(4, text), "text": ""},
            ])),
        )
        .unwrap();
        assert_eq!(out, "zero\none\nTWO\nTWO-B\nthree\n");
        assert_eq!(regions, vec![(0, 1), (2, 4), (5, 5)]);
    }

    #[test]
    fn a_stale_anchor_changes_nothing_and_shows_fresh_lines() {
        let text = "one\ntwo\nthree\n";
        let err = apply(text, &ops(json!([{"start": "2:fff", "text": "x"}]))).unwrap_err().to_string();
        assert!(err.contains("nothing was changed"), "{err}");
        assert!(err.contains(&format!("{}\ttwo", a(2, text))), "{err}");
        let err = apply(text, &ops(json!([{"start": "9:abc", "text": "x"}]))).unwrap_err().to_string();
        assert!(err.contains("past the end"), "{err}");
    }

    #[test]
    fn overlapping_edits_are_refused() {
        let text = "a\nb\nc\n";
        let r = apply(
            text,
            &ops(json!([
                {"start": a(1, text), "end": a(2, text), "text": "x"},
                {"start": a(2, text), "text": "y"},
            ])),
        );
        assert!(r.unwrap_err().to_string().contains("overlap"));
    }

    #[test]
    fn keeps_crlf_and_a_missing_final_newline() {
        let text = "a\r\nb\r\nc";
        let (out, _) = apply(text, &ops(json!([{"start": a(2, text), "text": "B"}]))).unwrap();
        assert_eq!(out, "a\r\nB\r\nc");
    }

    #[test]
    fn the_reply_shows_new_anchors_that_work_for_the_next_edit() {
        let dir = std::env::temp_dir().join(format!("dibber-hashline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "fn main() {\n    old();\n}\n").unwrap();
        let ctx = ToolCtx::new(dir.clone(), vec![]);
        let text = std::fs::read_to_string(dir.join("f.txt")).unwrap();
        let ToolResult::Output(reply) = EditLines
            .run(json!({"path":"f.txt","edits":[{"start": a(2, &text), "text":"    new();\n    more();"}]}), &ctx)
            .unwrap()
        else {
            panic!()
        };
        let next = reply.lines().find(|l| l.ends_with("more();")).unwrap().split('\t').next().unwrap().to_string();
        EditLines.run(json!({"path":"f.txt","edits":[{"after": next, "text":"    last();"}]}), &ctx).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "fn main() {\n    new();\n    more();\n    last();\n}\n"
        );
    }
}
