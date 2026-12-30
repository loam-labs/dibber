//! Skills: short how-to guides an agent loads on demand with `use_skill`,
//! so role prompts stay about the role and situational know-how ("how to
//! check a page", "how to resolve a merge conflict") is read only when needed.
//!
//! Skills follow the open Agent Skills format (agentskills.io), so the same
//! folders work in Codex, Claude Code, Copilot, Gemini CLI and OpenCode: a
//! folder per skill holding `SKILL.md` (frontmatter + guide) and, optionally,
//! files it refers to (`scripts/`, `references/`, `assets/`).
//!
//! Layered, most specific wins:
//!   1. `<repo>/.agents/skills/<name>/SKILL.md`  (this project; the only place Dibber writes)
//!   2. `<repo>/.claude/skills/<name>/SKILL.md`  (Claude Code's folder, read only)
//!   3. `~/.agents/skills/<name>/SKILL.md`       (yours, shared by every agent tool)
//!   4. legacy `<repo>/.dibber/skills/<name>.md` and `~/.dibber/skills/<name>.md`,
//!      read until the "Adopt AGENTS.md and Agent Skills" chore moves them
//!   5. built-in `prompts/skills/<name>/SKILL.md`
//!
//! ```text
//! ---
//! name: check-page            # must match the folder name
//! description: One line shown in the role's skill index
//! metadata:
//!   dibber-roles: coder reviewer   # omit = every role
//! ---
//! ```
//!
//! Without frontmatter, the description is the first non-empty line and
//! every role sees it. `allowed-tools` (experimental in the spec) is ignored:
//! a role's tools are fixed by `roles.rs`.
//!
//! Project skills also carry bookkeeping the skillsmith ceremony keeps
//! (`skillsmith.rs`) in `metadata`: `dibber-origin` (skillsmith | human),
//! `dibber-added` (YYYY-MM-DD), `dibber-status` (trial | kept) and
//! `dibber-watch` (text in run transcripts the skill is meant to make rarer).
//! Drafts wait in `.dibber/skills/proposed/` and retired skills move to
//! `.dibber/skills/retired/`, where no agent tool loads them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::config::{DIBBER_DIR, dibber_home};
use crate::workflow::Role;

const BUILTIN: &[(&str, &str)] = &[
    ("check-page", include_str!("../prompts/skills/check-page/SKILL.md")),
    ("merge-conflicts", include_str!("../prompts/skills/merge-conflicts/SKILL.md")),
    ("using-pictures", include_str!("../prompts/skills/using-pictures/SKILL.md")),
    (WEB_SKILL, include_str!("../prompts/skills/web-research/SKILL.md")),
    ("writing-tests", include_str!("../prompts/skills/writing-tests/SKILL.md")),
];

/// Offered only when the project has the web tools on (`[web] enabled`).
pub const WEB_SKILL: &str = "web-research";

/// The file in a skill's folder that holds the guide.
pub const SKILL_FILE: &str = "SKILL.md";

/// Where a skill came from (the most specific layer wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Source {
    #[default]
    Builtin,
    /// `<repo>/.dibber/skills/*.md` or `~/.dibber/skills/*.md` (old flat files)
    Legacy,
    /// `~/.agents/skills/`
    Global,
    /// `<repo>/.claude/skills/`
    ProjectCompat,
    /// `<repo>/.agents/skills/`
    Project,
}

/// A skill: a how-to guide an agent can load on demand.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Skill {
    pub name: String,
    /// The spec's `description`: what it's for and when to use it.
    pub summary: String,
    /// Roles it is offered to (`as_str` names); empty = all.
    pub roles: Vec<String>,
    /// The guide itself, without frontmatter.
    pub body: String,
    pub source: Source,
    /// `skillsmith` or `human` (empty = not recorded, treated as human).
    pub origin: String,
    /// When it was added, `YYYY-MM-DD` (empty = unknown).
    pub added: String,
    /// `trial` while it proves itself, else `kept` (empty = kept).
    pub status: String,
    /// Text in run transcripts this skill should make rarer (empty = none).
    pub watch: String,
    /// The skill's folder (None for built-ins and legacy flat files).
    pub dir: Option<PathBuf>,
    /// Files next to `SKILL.md`, relative to `dir`, at most one folder deep.
    pub files: Vec<String>,
}

impl Skill {
    /// Is this skill offered to `role`?
    pub fn for_role(&self, role: Role) -> bool {
        self.roles.is_empty() || self.roles.iter().any(|r| r == role.as_str())
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Front {
    name: String,
    description: String,
    metadata: BTreeMap<String, serde_yaml::Value>,
    // Legacy `.dibber/skills/*.md` keys.
    summary: String,
    roles: Vec<String>,
    origin: String,
    added: String,
    status: String,
    watch: String,
}

impl Front {
    /// `metadata.dibber-<key>`, else the legacy top-level key.
    fn get(&self, key: &str, legacy: &str) -> String {
        match self.metadata.get(&format!("dibber-{key}")) {
            Some(serde_yaml::Value::String(s)) => s.trim().to_string(),
            Some(serde_yaml::Value::Null) | None => legacy.trim().to_string(),
            Some(v) => serde_yaml::to_string(v).unwrap_or_default().trim().to_string(),
        }
    }
}

/// Split `---` frontmatter from the body (frontmatter optional).
fn split(text: &str) -> (Front, String) {
    let text = text.replace("\r\n", "\n");
    match text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---")) {
        Some((yaml, body)) => {
            (serde_yaml::from_str::<Front>(yaml).unwrap_or_default(), body.trim_start_matches('-').trim().to_string())
        }
        None => (Front::default(), text.trim().to_string()),
    }
}

/// The `name` a SKILL.md declares (empty when it declares none).
pub fn declared_name(text: &str) -> String {
    split(text).0.name.trim().to_string()
}

/// Parse a skill file's text (frontmatter optional).
pub fn parse(name: &str, text: &str) -> Skill {
    let (front, body) = split(text);
    let described = [front.description.trim(), front.summary.trim()].into_iter().find(|s| !s.is_empty());
    let summary = match described {
        Some(s) => s.to_string(),
        None => body
            .lines()
            .map(|l| l.trim().trim_start_matches('#').trim())
            .find(|l| !l.is_empty())
            .unwrap_or(name)
            .to_string(),
    };
    let roles = match front.metadata.get("dibber-roles") {
        Some(serde_yaml::Value::String(s)) => s.split([' ', ',']).map(str::to_string).collect(),
        Some(serde_yaml::Value::Sequence(v)) => v.iter().filter_map(|r| r.as_str().map(str::to_string)).collect(),
        _ => front.roles.clone(),
    };
    let roles = roles.iter().map(|r| r.trim().to_lowercase()).filter(|r| !r.is_empty()).collect();
    Skill {
        name: name.to_string(),
        summary,
        roles,
        body,
        source: Source::Builtin,
        origin: front.get("origin", &front.origin),
        added: front.get("added", &front.added),
        status: front.get("status", &front.status).to_lowercase(),
        watch: front.get("watch", &front.watch),
        dir: None,
        files: vec![],
    }
}

/// The spec's rule for names: 1-64 of `a-z`, `0-9` and `-`, no leading,
/// trailing or doubled hyphen.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

/// `<repo>/.agents/skills/`: the only place Dibber writes skills.
pub fn project_dir(repo: &Path) -> PathBuf {
    repo.join(".agents").join("skills")
}

/// `<repo>/.dibber/skills/`: drafts (`proposed/`), retired skills
/// (`retired/`) and, in older projects, flat legacy skill files.
pub fn state_dir(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("skills")
}

/// `~/.agents/skills/`. With `$DIBBER_HOME` set (a sandbox), the sandbox's
/// own `.agents/skills/` instead, so trying things never reads your real ones.
pub fn user_dir() -> PathBuf {
    match std::env::var_os("DIBBER_HOME") {
        Some(dir) => PathBuf::from(dir).join(".agents").join("skills"),
        None => dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".agents").join("skills"),
    }
}

/// Folder layers, least specific first.
fn folder_layers(repo: &Path) -> [(PathBuf, Source); 3] {
    [
        (user_dir(), Source::Global),
        (repo.join(".claude").join("skills"), Source::ProjectCompat),
        (project_dir(repo), Source::Project),
    ]
}

/// Flat legacy layers, least specific first.
fn legacy_layers(repo: &Path) -> [PathBuf; 2] {
    [dibber_home().join("skills"), state_dir(repo)]
}

/// Is `name` a skill that ships with Dibber?
pub fn is_builtin(name: &str) -> bool {
    BUILTIN.iter().any(|(n, _)| *n == name)
}

/// Files in a skill folder other than SKILL.md, one level of subfolders deep.
fn skill_files(dir: &Path) -> Vec<String> {
    let mut out = vec![];
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let p = e.path();
        if p.is_file() && name != SKILL_FILE {
            out.push(name);
        } else if p.is_dir()
            && let Ok(sub) = std::fs::read_dir(&p)
        {
            out.extend(
                sub.flatten()
                    .filter(|s| s.path().is_file())
                    .map(|s| format!("{name}/{}", s.file_name().to_string_lossy())),
            );
        }
    }
    out.sort();
    out
}

/// A folder layer's skills. Folders whose SKILL.md names another skill
/// are skipped (see `problems`).
fn read_folder_layer(dir: &Path, source: Source, out: &mut BTreeMap<String, Skill>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let folder = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(text) = std::fs::read_to_string(folder.join(SKILL_FILE)) else { continue };
        let declared = declared_name(&text);
        if !declared.is_empty() && declared != name {
            continue;
        }
        let files = skill_files(&folder);
        out.insert(name.clone(), Skill { source, files, dir: Some(folder), ..parse(&name, &text) });
    }
}

fn read_legacy_layer(dir: &Path, out: &mut BTreeMap<String, Skill>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_file()
            && p.extension().is_some_and(|x| x == "md")
            && let (Some(stem), Ok(text)) = (p.file_stem(), std::fs::read_to_string(&p))
        {
            let name = stem.to_string_lossy().to_string();
            out.insert(name.clone(), Skill { source: Source::Legacy, ..parse(&name, &text) });
        }
    }
}

/// Every skill available in this project, by name (most specific layer wins).
pub fn all(repo: &Path) -> BTreeMap<String, Skill> {
    let mut out: BTreeMap<String, Skill> = BUILTIN.iter().map(|(n, t)| (n.to_string(), parse(n, t))).collect();
    for dir in legacy_layers(repo) {
        read_legacy_layer(&dir, &mut out);
    }
    for (dir, source) in folder_layers(repo) {
        read_folder_layer(&dir, source, &mut out);
    }
    out
}

/// Legacy flat skill files in this project (`.dibber/skills/*.md`), which
/// the adoption chore moves to `.agents/skills/`.
pub fn legacy_project_files(repo: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(state_dir(repo)) else { return vec![] };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "md"))
        .collect();
    out.sort();
    out
}

/// Skill folders that won't load, with why: a SKILL.md whose `name` isn't
/// its folder's, or a folder name the spec doesn't allow.
pub fn problems(repo: &Path) -> Vec<String> {
    let mut out = vec![];
    for (dir, _) in folder_layers(repo) {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(text) = std::fs::read_to_string(e.path().join(SKILL_FILE)) else { continue };
            let declared = declared_name(&text);
            if !declared.is_empty() && declared != name {
                out.push(format!("{}: `name: {declared}` must match its folder `{name}`", e.path().display()));
            } else if !valid_name(&name) {
                out.push(format!("{}: skill names use only a-z, 0-9 and single hyphens", e.path().display()));
            }
        }
    }
    out
}

/// The skills offered to one role.
pub fn for_role(repo: &Path, role: Role) -> Vec<Skill> {
    all(repo).into_values().filter(|s| s.for_role(role)).collect()
}

/// Load one skill's guide for `use_skill`.
pub fn load(repo: &Path, role: Role, name: &str) -> Result<Skill> {
    let name = name.trim().trim_end_matches(".md").trim_end_matches("/SKILL");
    let offered = for_role(repo, role);
    match offered.iter().find(|s| s.name == name) {
        Some(s) => Ok(s.clone()),
        None => {
            let names: Vec<_> = offered.iter().map(|s| s.name.as_str()).collect();
            bail!(
                "no skill named {name:?}; available: {}",
                if names.is_empty() { "none".into() } else { names.join(", ") }
            )
        }
    }
}

/// Read one of a skill's own files (`references/x.md`, `scripts/y.sh`).
/// Only files listed in `skill.files`: nothing outside its folder.
pub fn read_file(skill: &Skill, file: &str) -> Result<String> {
    let file = file.trim().trim_start_matches("./").replace('\\', "/");
    let Some(dir) = &skill.dir else { bail!("`{}` has no files besides its guide", skill.name) };
    if !skill.files.contains(&file) {
        let list = if skill.files.is_empty() { "none".to_string() } else { skill.files.join(", ") };
        bail!("`{}` has no file {file:?}; its files: {list}", skill.name);
    }
    Ok(String::from_utf8_lossy(&std::fs::read(dir.join(&file))?).into_owned())
}

/// The index that goes in the system prompt (empty when there are none).
pub fn index(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let lines: Vec<_> = skills.iter().map(|s| format!("- `{}`: {}", s.name, s.summary)).collect();
    format!(
        "# Skills\n\nHow-to guides you can load with `use_skill` when the situation comes up \
         (load one before doing that kind of work, not \"just in case\"):\n{}",
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_frontmatter_legacy_frontmatter_or_first_line() {
        let s = parse(
            "x",
            "---\nname: x\ndescription: Do X well\nmetadata:\n  dibber-roles: coder reviewer\n  dibber-status: Trial\n  dibber-watch: \"error: db\"\n---\n\nStep 1.\n",
        );
        assert_eq!((s.summary.as_str(), s.body.as_str()), ("Do X well", "Step 1."));
        assert_eq!(s.roles, vec!["coder", "reviewer"]);
        assert_eq!((s.status.as_str(), s.watch.as_str()), ("trial", "error: db"));
        assert!(s.for_role(Role::Coder) && !s.for_role(Role::Refiner));

        let old = parse("y", "---\nsummary: Old style\nroles: [coder]\nstatus: kept\n---\nBody");
        assert_eq!((old.summary.as_str(), old.status.as_str()), ("Old style", "kept"));
        assert!(old.for_role(Role::Coder) && !old.for_role(Role::Reviewer));

        let s = parse("z", "\n# Deploying safely\nStep 1.");
        assert_eq!(s.summary, "Deploying safely");
        assert!(s.for_role(Role::Refiner));
    }

    #[test]
    fn names_follow_the_spec() {
        for ok in ["a", "seed-db", "v2-migrate"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-a", "a-", "a--b", "Seed", "a_b", "a.b", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn builtins_follow_the_spec() {
        for (name, text) in BUILTIN {
            let s = parse(name, text);
            assert_eq!(declared_name(text), *name, "name matches its folder");
            assert!(valid_name(name));
            assert!(!s.summary.is_empty() && s.summary.len() <= 1024, "{name}: description");
            assert!(!s.roles.is_empty() && !s.body.starts_with("---"), "{name}");
        }
        let tests = parse("writing-tests", BUILTIN.iter().find(|(n, _)| *n == "writing-tests").unwrap().1);
        assert!(tests.for_role(Role::Coder) && tests.for_role(Role::Reviewer) && !tests.for_role(Role::Refiner));
    }

    fn skill(dir: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join(SKILL_FILE), text).unwrap();
    }

    #[test]
    fn layers_override_and_filter_by_role() {
        let repo = std::env::temp_dir().join(format!("dibber-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        crate::config::init_project(&repo).unwrap();
        let agents = project_dir(&repo);
        let claude = repo.join(".claude/skills");
        skill(
            &agents,
            "check-page",
            "---\nname: check-page\ndescription: Ours\nmetadata:\n  dibber-roles: coder\n---\nUse port 4000.",
        );
        skill(&claude, "release", "# Cutting a release\nTag it.");
        skill(&claude, "seed-db", "---\ndescription: Claude's\n---\nclaude");
        skill(&agents, "seed-db", "---\ndescription: Agents'\n---\nagents");
        skill(&agents, "wrong", "---\nname: other\n---\nskipped");
        std::fs::create_dir_all(agents.join("seed-db/references")).unwrap();
        std::fs::write(agents.join("seed-db/references/schema.sql"), "create table t();").unwrap();
        std::fs::create_dir_all(state_dir(&repo)).unwrap();
        std::fs::write(state_dir(&repo).join("legacy.md"), "---\nsummary: Old\n---\nold").unwrap();

        let coder = load(&repo, Role::Coder, "check-page").unwrap();
        assert_eq!((coder.body.as_str(), coder.source), ("Use port 4000.", Source::Project));
        assert!(load(&repo, Role::Reviewer, "check-page").is_err(), "project copy narrowed it to the coder");
        assert_eq!(load(&repo, Role::Refiner, "release").unwrap().source, Source::ProjectCompat);
        assert_eq!(load(&repo, Role::Refiner, "legacy.md").unwrap().source, Source::Legacy);
        let seed = load(&repo, Role::Coder, "seed-db").unwrap();
        assert_eq!(seed.body, "agents", ".agents beats .claude");
        assert_eq!(seed.files, vec!["references/schema.sql"]);
        assert_eq!(read_file(&seed, "./references/schema.sql").unwrap(), "create table t();");
        assert!(read_file(&seed, "../check-page/SKILL.md").is_err(), "only the skill's own files");
        assert!(read_file(&coder, "SKILL.md").is_err());
        assert!(load(&repo, Role::Coder, "wrong").is_err() && load(&repo, Role::Coder, "other").is_err());
        assert_eq!(problems(&repo).len(), 1, "{:?}", problems(&repo));
        assert_eq!(legacy_project_files(&repo).len(), 1);
        let err = load(&repo, Role::Refiner, "nope").unwrap_err().to_string();
        assert!(err.contains("legacy, release"), "{err}");
        assert!(index(&for_role(&repo, Role::Coder)).contains("- `release`: Cutting a release"));
        let _ = std::fs::remove_dir_all(&repo);
    }
}
