//! File tools: read, write, exact-string edit, list, grep. The line-anchored
//! edit for `edit_mode = "hashline"` is in `hashline.rs`.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult, arg_opt_u64, arg_str, truncate};

/// Directories no agent should wade through.
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv", "dist", "build", "runs"];
const MAX_READ: usize = 60_000;

/// The `read_file` tool.
pub struct ReadFile;
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a text file (path relative to the project root). Each line is shown as \
         its number, a tab, then the line exactly as in the file (copy indentation from \
         after the tab). Use offset/limit (1-based line numbers) for big files."
    }
    fn parameters(&self) -> Value {
        read_parameters()
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        read(&args, ctx, false)
    }
}

/// `read_file` for `edit_mode = "hashline"`: each line carries the anchor
/// `edit_file` takes (see `hashline.rs`).
pub struct ReadAnchored;
impl Tool for ReadAnchored {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a text file (path relative to the project root). Each line is shown as \
         its anchor (line number:hash, e.g. 12:a3f), a tab, then the line exactly as in \
         the file. edit_file takes these anchors. Use offset/limit (1-based line numbers) \
         for big files."
    }
    fn parameters(&self) -> Value {
        read_parameters()
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        read(&args, ctx, true)
    }
}

fn read_parameters() -> Value {
    json!({"type":"object","properties":{
        "path":{"type":"string"},
        "offset":{"type":"integer","description":"first line, 1-based"},
        "limit":{"type":"integer","description":"max lines"}
    },"required":["path"]})
}

fn read(args: &Value, ctx: &ToolCtx, anchored: bool) -> Result<ToolResult> {
    let rel = arg_str(args, "path")?;
    let path = ctx.resolve(&rel)?;
    // Plain words instead of the OS's ("Access is denied", "os error 2").
    if path.is_dir() {
        bail!("`{rel}` is a folder, not a file. Use list_dir to see what's in it");
    }
    if !path.exists() {
        bail!("no such file: `{rel}`. Use list_dir or grep to find the right path");
    }
    let (text, lossy) = read_lossy(&path)?;
    let offset = arg_opt_u64(args, "offset").unwrap_or(1).max(1) as usize;
    let limit = arg_opt_u64(args, "limit").unwrap_or(u64::MAX) as usize;
    let mut out = String::new();
    if anchored {
        let lines: Vec<&str> = text.lines().collect();
        out = super::hashline::tagged(&lines, offset, offset.saturating_add(limit).saturating_sub(1));
    } else {
        for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
            out.push_str(&format!("{:>5}\t{line}\n", i + 1));
        }
    }
    if out.is_empty() {
        out = "(empty)".into();
    }
    if lossy {
        out = format!("(note: {LOSSY_NOTE})\n{out}");
    }
    Ok(ToolResult::Output(truncate(&out, MAX_READ)))
}

/// The `write_file` tool.
pub struct WriteFile;
impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Create or overwrite a file with the given content. Prefer edit_file for changes to existing files."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string"},"content":{"type":"string"}
        },"required":["path","content"]})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let path = ctx.resolve(&arg_str(&args, "path")?)?;
        let content = arg_str(&args, "content")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &content)?;
        Ok(ctx.after_edit(&path, format!("wrote {} bytes", content.len())))
    }
}

/// The `edit_file` tool: replace text in a file.
pub struct EditFile;
impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Replace an exact snippet in a file. old_text must appear exactly once \
         (include surrounding lines to make it unique). Whitespace matters."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}
        },"required":["path","old_text","new_text"]})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let path = ctx.resolve(&arg_str(&args, "path")?)?;
        let old = arg_str(&args, "old_text")?;
        let new = arg_str(&args, "new_text")?;
        let (text, lossy) = read_lossy(&path)?;
        // Files with Windows line endings: match the model's \n text against \r\n.
        let crlf = text.contains("\r\n");
        let (old, new) = if crlf && !old.contains("\r\n") {
            (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
        } else {
            (old, new)
        };
        let note = if lossy { format!(" ({LOSSY_NOTE})") } else { String::new() };
        match text.matches(&old).count() {
            // Models often resend an edit that already went through.
            0 if !new.trim().is_empty() && text.contains(&new) => bail!(
                "old_text not found, but new_text is already in the file: this edit was most likely \
                 applied by an earlier call. Read the file before editing it again."
            ),
            // Small models often misjudge indentation; match whole lines ignoring it.
            0 => match replace_ignoring_indent(&text, &old, &new, crlf) {
                Ok(edited) => {
                    std::fs::write(&path, edited)?;
                    return Ok(ctx.after_edit(
                        &path,
                        format!(
                            "edited (old_text matched only when ignoring indentation; new_text was \
                             re-indented to fit. Read the lines back if indentation matters){note}"
                        ),
                    ));
                }
                Err(why) => bail!("old_text not found{why}. Re-read those lines and copy the snippet exactly."),
            },
            1 => {}
            n => bail!("old_text appears {n} times; include more surrounding lines"),
        }
        let at = text.find(&old).unwrap_or(0);
        let edited = text.replacen(&old, &new, 1);
        std::fs::write(&path, &edited)?;
        let shown = changed_lines(&edited, at, new.len());
        Ok(ctx.after_edit(&path, format!("edited{note}. The changed lines now:\n{shown}")))
    }
}

/// The lines a replacement at byte `at` of `len` bytes now covers, with one
/// line of context each side and their numbers, so the model need not read
/// the file back to check the edit. Capped: a huge edit shows only its start.
fn changed_lines(text: &str, at: usize, len: usize) -> String {
    const MAX: usize = 3000;
    let first = text[..at].matches('\n').count();
    let last = first + text[at..at + len].trim_end_matches('\n').matches('\n').count();
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return "(the file is now empty)\n".into();
    }
    let (a, b) = (first.saturating_sub(1), (last + 1).min(lines.len() - 1));
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate().take(b + 1).skip(a) {
        let row = format!("{:>4}| {}\n", i + 1, line.trim_end_matches('\r'));
        if out.len() + row.len() > MAX {
            out.push_str(&format!("... {} more lines\n", b - i + 1));
            break;
        }
        out.push_str(&row);
    }
    out
}

pub(super) const LOSSY_NOTE: &str = "this file isn't valid UTF-8, maybe from a script that wrote it in another \
     encoding; the bad bytes show as \u{FFFD}, and an edit saves them as that";

/// A file's text. Invalid UTF-8 (often a script that wrote cp1252) is decoded
/// lossily instead of failing, so the model can still read and repair the file.
pub(super) fn read_lossy(path: &Path) -> Result<(String, bool)> {
    let bytes = std::fs::read(path)?;
    Ok(match String::from_utf8(bytes) {
        Ok(s) => (s, false),
        Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
    })
}

/// Replace the one run of whole lines in `text` that equals `old` line by
/// line once leading/trailing whitespace is ignored. `new` is shifted from
/// `old`'s indentation to the file's. The error says why nothing was replaced.
fn replace_ignoring_indent(text: &str, old: &str, new: &str, crlf: bool) -> Result<String, &'static str> {
    let want: Vec<&str> = old.lines().map(str::trim).collect();
    if want.iter().all(|l| l.is_empty()) {
        return Err("");
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let starts: Vec<usize> = (0..lines.len().saturating_sub(want.len() - 1))
        .filter(|&i| want.iter().zip(&lines[i..]).all(|(w, l)| l.trim() == *w))
        .collect();
    let &[start] = starts.as_slice() else {
        return Err(if starts.is_empty() { "" } else { " (and it is ambiguous even ignoring indentation)" });
    };
    let indent = |l: &str| l[..l.len() - l.trim_start().len()].to_string();
    let first = want.iter().position(|l| !l.is_empty()).unwrap_or(0);
    let from = indent(old.lines().nth(first).unwrap_or(""));
    let to = indent(lines[start + first]);
    let eol = if crlf { "\r\n" } else { "\n" };
    let mut block: Vec<String> = new
        .lines()
        .map(|l| match l.strip_prefix(from.as_str()) {
            Some(rest) if !l.trim().is_empty() => format!("{to}{rest}"),
            _ => l.trim_end_matches('\r').to_string(),
        })
        .collect();
    let end = start + want.len();
    let mut out: String = lines[..start].concat();
    if !block.is_empty() {
        if lines[end - 1].ends_with('\n') {
            block.push(String::new()); // keep the replaced block's final newline
        }
        out.push_str(&block.join(eol));
    }
    out.push_str(&lines[end..].concat());
    Ok(out)
}

/// The `list_dir` tool.
pub struct ListDir;
impl Tool for ListDir {
    fn name(&self) -> &str {
        "list_dir"
    }
    fn description(&self) -> &str {
        "List files under a directory (default: project root), up to `depth` levels (default 2). \
         With `glob` (e.g. '*.css', 'src/**/test_*.py'), find matching files at any depth instead. \
         Skips what .gitignore ignores."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string"},"depth":{"type":"integer"},"glob":{"type":"string"}
        }})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let dir = ctx.resolve(rel)?;
        let glob = args.get("glob").and_then(Value::as_str).map(glob_matcher).transpose()?;
        // A glob searches the whole tree unless told otherwise.
        let depth = arg_opt_u64(&args, "depth").map(|d| d as usize).or(if glob.is_some() { None } else { Some(2) });
        let mut out = vec![];
        walk(&dir, &ctx.root, depth, &mut |p, is_dir| {
            match &glob {
                Some(g) if is_dir || !g.is_match(p) => {}
                Some(_) => out.push(p.to_string()),
                None => out.push(if is_dir { format!("{p}/") } else { p.to_string() }),
            }
            out.len() < 500
        })?;
        Ok(ToolResult::Output(if out.is_empty() { "(nothing found)".into() } else { out.join("\n") }))
    }
}

/// The `grep` tool: search file contents.
pub struct Grep;
impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search file contents (case-insensitive). Returns path:line: text. `text` is literal unless \
         `regex` is true. Optional `path` limits the search to a subdirectory or one file, `glob` to \
         matching files (e.g. '*.rs'). Skips binary files and what .gitignore ignores."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "text":{"type":"string"},"path":{"type":"string"},
            "regex":{"type":"boolean"},"glob":{"type":"string"}
        },"required":["text"]})
    }
    fn run(&self, args: Value, ctx: &ToolCtx) -> Result<ToolResult> {
        let text = arg_str(&args, "text")?;
        let is_regex = args.get("regex").and_then(Value::as_bool).unwrap_or(false);
        let pattern = if is_regex { text } else { regex::escape(&text) };
        let re = regex::RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
            .map_err(|e| anyhow::anyhow!("invalid regex: {e}"))?;
        let glob = args.get("glob").and_then(Value::as_str).map(glob_matcher).transpose()?;
        let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let dir = ctx.resolve(rel)?;
        let mut hits = vec![];
        let search = |p: &str, hits: &mut Vec<String>| {
            let Some(text) = read_text(&ctx.root.join(p)) else { return };
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    // Minified files have endless lines: show the start only.
                    hits.push(format!("{p}:{}: {}", i + 1, truncate_line(line.trim(), 300)));
                }
            }
        };
        if dir.is_file() {
            // Models often point grep at the one file they care about.
            let p = dir.strip_prefix(&ctx.root).unwrap_or(&dir).to_string_lossy().replace('\\', "/");
            search(&p, &mut hits);
        } else {
            walk(&dir, &ctx.root, None, &mut |p, is_dir| {
                if !is_dir && glob.as_ref().is_none_or(|g| g.is_match(p)) {
                    search(p, &mut hits);
                }
                hits.len() < 200
            })?;
        }
        Ok(ToolResult::Output(if hits.is_empty() { "no matches".into() } else { hits.join("\n") }))
    }
}

/// A glob over project-relative paths. `*` also crosses folders, so '*.css'
/// finds every stylesheet.
fn glob_matcher(glob: &str) -> Result<globset::GlobMatcher> {
    Ok(globset::GlobBuilder::new(glob.trim())
        .literal_separator(false)
        .build()
        .map_err(|e| anyhow::anyhow!("invalid glob {glob:?}: {e}"))?
        .compile_matcher())
}

/// A file's text, or None for binary, huge or unreadable files.
fn read_text(path: &Path) -> Option<String> {
    if std::fs::metadata(path).ok()?.len() > 2_000_000 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes[..bytes.len().min(8000)].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn truncate_line(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &line[..i]),
        None => line.to_string(),
    }
}

/// Walk `dir` in name order, like ripgrep: .gitignore is respected (even
/// outside a git repo), hidden files are included, `SKIP_DIRS` are never
/// entered. `depth` None = no limit. `visit(relative_path, is_dir)` returns
/// false to stop.
fn walk(dir: &Path, root: &Path, depth: Option<usize>, visit: &mut dyn FnMut(&str, bool) -> bool) -> Result<()> {
    if !dir.is_dir() {
        bail!("not a directory: {}", dir.strip_prefix(root).unwrap_or(dir).display());
    }
    let walker = ignore::WalkBuilder::new(dir)
        .hidden(false)
        .require_git(false)
        .git_global(false)
        .max_depth(depth)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|e| !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
        .build();
    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
        if !visit(&rel, entry.file_type().is_some_and(|t| t.is_dir())) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(name: &str) -> ToolCtx {
        let dir = std::env::temp_dir().join(format!("dibber-fs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        ToolCtx::new(dir, vec![])
    }

    fn out(r: Result<ToolResult>) -> String {
        match r.unwrap() {
            ToolResult::Output(s) => s,
            _ => panic!("unexpected result"),
        }
    }

    #[test]
    fn write_edit_read_grep() {
        let c = ctx("rw");
        out(WriteFile.run(json!({"path":"src/a.txt","content":"one\ntwo\nthree\n"}), &c));
        out(EditFile.run(json!({"path":"src/a.txt","old_text":"two","new_text":"TWO"}), &c));
        let read = out(ReadFile.run(json!({"path":"src/a.txt","offset":2,"limit":1}), &c));
        assert_eq!(read.trim(), "2\tTWO");
        assert!(EditFile.run(json!({"path":"src/a.txt","old_text":"nope","new_text":"x"}), &c).is_err());
        let again = EditFile.run(json!({"path":"src/a.txt","old_text":"two","new_text":"TWO"}), &c);
        assert!(format!("{:#}", again.err().unwrap()).contains("applied by an earlier call"));
        let hits = out(Grep.run(json!({"text":"three"}), &c));
        assert_eq!(hits, "src/a.txt:3: three");
        let ls = out(ListDir.run(json!({}), &c));
        assert_eq!(ls, "src/\nsrc/a.txt");
        // grep on one file, and plain errors for a folder or a missing file.
        assert_eq!(out(Grep.run(json!({"text":"three","path":"./src/a.txt"}), &c)), "src/a.txt:3: three");
        assert_eq!(out(Grep.run(json!({"text":"nope","path":"src/a.txt"}), &c)), "no matches");
        let err = |r: Result<ToolResult>| format!("{:#}", r.err().unwrap());
        assert!(err(ReadFile.run(json!({"path":"src"}), &c)).contains("is a folder"));
        assert!(err(ReadFile.run(json!({"path":"src/b.txt"}), &c)).contains("no such file: `src/b.txt`"));
        let _ = std::fs::remove_dir_all(&c.root);
    }

    #[test]
    fn edit_tolerates_wrong_indentation() {
        let c = ctx("indent");
        let file = "fn a() {\n    if x {\n        y();\n    }\n}\n";
        out(WriteFile.run(json!({"path":"a.rs","content":file}), &c));
        // The model thought the block was indented by 6 and 8, not 4 and 8.
        let r = out(EditFile.run(
            json!({"path":"a.rs","old_text":"      if x {\n        y();\n","new_text":"      if x {\n        z();\n        w();\n"}),
            &c,
        ));
        assert!(r.contains("ignoring indentation"), "{r}");
        let got = std::fs::read_to_string(c.root.join("a.rs")).unwrap();
        assert_eq!(got, "fn a() {\n    if x {\n      z();\n      w();\n    }\n}\n");
        // Still refused when the lines aren't there at all, or are ambiguous.
        assert!(EditFile.run(json!({"path":"a.rs","old_text":"nope()","new_text":"x"}), &c).is_err());
        out(WriteFile.run(json!({"path":"b.rs","content":"  a\nb\n    a\n"}), &c));
        let err = EditFile.run(json!({"path":"b.rs","old_text":"\ta","new_text":"c"}), &c).err().unwrap();
        assert!(format!("{err:#}").contains("ambiguous"));
        let _ = std::fs::remove_dir_all(&c.root);
    }

    #[test]
    fn non_utf8_files_are_read_and_edited_lossily() {
        let c = ctx("lossy");
        // A cp1252 em dash (0x97), as a script on Windows might write it.
        std::fs::write(c.root.join("g.js"), b"// a \x97 b\nlet x = 1;\n").unwrap();
        let read = out(ReadFile.run(json!({"path":"g.js"}), &c));
        assert!(read.contains("let x = 1;") && read.contains("isn't valid UTF-8"), "{read}");
        let r = out(EditFile.run(json!({"path":"g.js","old_text":"x = 1","new_text":"x = 2"}), &c));
        assert!(r.contains("isn't valid UTF-8"));
        let got = std::fs::read_to_string(c.root.join("g.js")).unwrap();
        assert_eq!(got, "// a \u{FFFD} b\nlet x = 2;\n");
        let _ = std::fs::remove_dir_all(&c.root);
    }

    #[test]
    fn search_respects_gitignore_globs_and_binaries() {
        let c = ctx("search");
        let w = |p: &str, b: &[u8]| {
            std::fs::create_dir_all(c.root.join(p).parent().unwrap()).unwrap();
            std::fs::write(c.root.join(p), b).unwrap();
        };
        w(".gitignore", b"out/\n");
        w("out/gen.js", b"const needle = 1;");
        w("src/app.js", b"const Needle = 2;\nlet x = 3;");
        w("src/style.css", b".needle { color: red }");
        w("logo.png", b"\x89PNG\0\0needle");
        let hits = out(Grep.run(json!({"text":"needle"}), &c));
        assert_eq!(hits, "src/app.js:1: const Needle = 2;\nsrc/style.css:1: .needle { color: red }");
        let hits = out(Grep.run(json!({"text":"needle","glob":"*.css"}), &c));
        assert_eq!(hits, "src/style.css:1: .needle { color: red }");
        let hits = out(Grep.run(json!({"text":"(let|var) x","regex":true}), &c));
        assert_eq!(hits, "src/app.js:2: let x = 3;");
        assert!(Grep.run(json!({"text":"(","regex":true}), &c).is_err());
        let found = out(ListDir.run(json!({"glob":"*.js"}), &c));
        assert_eq!(found, "src/app.js");
        let _ = std::fs::remove_dir_all(&c.root);
    }

    #[test]
    fn edit_handles_crlf_files() {
        let c = ctx("crlf");
        std::fs::write(c.root.join("w.txt"), "a\r\nb\r\nc\r\n").unwrap();
        out(EditFile.run(json!({"path":"w.txt","old_text":"a\nb","new_text":"a\nB"}), &c));
        assert_eq!(std::fs::read_to_string(c.root.join("w.txt")).unwrap(), "a\r\nB\r\nc\r\n");
        let _ = std::fs::remove_dir_all(&c.root);
    }

    #[test]
    fn edit_reply_shows_changed_lines_numbered() {
        let c = ctx("shown");
        std::fs::write(c.root.join("s.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        let r = out(EditFile.run(json!({"path":"s.txt","old_text":"three","new_text":"THREE\nthree-b"}), &c));
        assert!(r.contains("   2| two\n   3| THREE\n   4| three-b\n   5| four\n"), "{r}");
        assert!(!r.contains("one") && !r.contains("five"), "{r}");
        let _ = std::fs::remove_dir_all(&c.root);
    }
}
