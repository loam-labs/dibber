//! Pull requests on a code host, for `merge = "github_pr"`.
//!
//! The orchestrator pushes the ticket branch with plain git, then asks a
//! `CodeHost` to open a PR and, later, what happened to it. The real host
//! shells out to the GitHub CLI (`gh`), the same way `git.rs` shells out to
//! git: Dibber behaves exactly like `gh` does in your terminal, and uses
//! whatever login `gh auth login` set up (no tokens in Dibber's config).
//!
//! The trait exists so tests can swap in a fake host.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::workflow::{ReviewComment, ReviewVerdict};

/// What a PR looks like right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrState {
    /// Still open. `conflicting` = the host says it can't merge cleanly;
    /// `checks` is what CI says about the branch.
    Open { conflicting: bool, checks: Checks },
    /// Merged; `commit` is the merge (or squash) commit, if the host says.
    Merged { commit: Option<String> },
    /// Closed without merging.
    Closed,
}

/// What a PR's CI checks say right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Checks {
    /// No checks (the repo has no CI, or the host couldn't say): don't wait.
    None,
    /// Some haven't finished.
    Pending,
    /// All finished and none failed.
    Passing,
    /// Finished, and these failed.
    Failing(Vec<FailedCheck>),
}

/// A CI check that failed on a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedCheck {
    pub name: String,
    /// The check's page (for GitHub Actions: `.../actions/runs/<id>/job/<id>`).
    pub link: String,
}

/// What is needed to open a pull request.
pub struct NewPr<'a> {
    pub branch: &'a str,
    pub base: &'a str,
    pub title: &'a str,
    pub body: &'a str,
}

/// What Dibber needs from a code host (GitHub): open, poll, review and merge pull requests.
pub trait CodeHost: Send + Sync {
    /// Can PRs be opened for a repo whose remote is `remote_url`? Err says why not.
    fn ready(&self, repo: &Path, remote_url: &str) -> std::result::Result<(), String>;
    /// Open a PR for `pr.branch` (already pushed), or return the open one
    /// that already exists for it. Returns the PR's URL.
    fn open_pr(&self, repo: &Path, pr: &NewPr) -> Result<String>;
    /// Look up a PR by the URL `open_pr` returned.
    fn pr_state(&self, repo: &Path, url: &str) -> Result<PrState>;
    /// The tail of a failed check's log, best effort (None = unavailable).
    fn failed_log(&self, _repo: &Path, _check: &FailedCheck) -> Result<Option<String>> {
        Ok(None)
    }
    /// Human reviews of a PR, oldest first, with their line comments.
    fn reviews(&self, _repo: &Path, _url: &str) -> Result<Vec<PrReview>> {
        Ok(vec![])
    }
    /// Merge a PR the PM approved on the host.
    fn merge_pr(&self, _repo: &Path, _url: &str) -> Result<()> {
        Ok(())
    }
    /// Replace a PR's description (e.g. new screenshots after a fix round).
    fn update_pr_body(&self, _repo: &Path, _url: &str, _body: &str) -> Result<()> {
        Ok(())
    }
}

/// One submitted review of a PR by a person, mapped onto the three outcomes
/// of the in-app review screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrReview {
    /// GitHub's review id; ids only grow, so "newer" means a bigger id.
    pub id: u64,
    pub verdict: ReviewVerdict,
    pub note: String,
    pub comments: Vec<ReviewComment>,
}

#[derive(Deserialize)]
struct GhUser {
    #[serde(default)]
    login: String,
    #[serde(default, rename = "type")]
    kind: String,
}

/// One entry of `GET /repos/{o}/{r}/pulls/{n}/reviews`.
#[derive(Deserialize)]
struct GhReview {
    id: u64,
    #[serde(default)]
    user: Option<GhUser>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
}

/// One entry of `GET /repos/{o}/{r}/pulls/{n}/comments`. `line` is null once
/// the code it was on has changed; `original_line` is then all that's left.
#[derive(Deserialize)]
struct GhReviewComment {
    #[serde(default)]
    pull_request_review_id: Option<u64>,
    #[serde(default)]
    path: String,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    original_line: Option<u32>,
    #[serde(default)]
    start_line: Option<u32>,
    #[serde(default)]
    body: String,
}

/// `gh api --paginate` prints one JSON array per page, back to back.
fn parse_pages<T: serde::de::DeserializeOwned>(json: &str) -> Vec<T> {
    serde_json::Deserializer::from_str(json)
        .into_iter::<Vec<T>>()
        .map_while(std::result::Result::ok)
        .flatten()
        .collect()
}

/// Human, submitted reviews newer than `after`, oldest first, from the two
/// REST responses. Bots, pending and dismissed reviews are skipped, and so
/// is a plain comment with nothing in it.
pub fn parse_reviews(reviews_json: &str, comments_json: &str, after: u64) -> Vec<PrReview> {
    let comments: Vec<GhReviewComment> = parse_pages(comments_json);
    let mut out: Vec<PrReview> = parse_pages::<GhReview>(reviews_json)
        .into_iter()
        .filter(|r| r.id > after)
        .filter(|r| r.user.as_ref().is_some_and(|u| u.kind == "User" && !u.login.ends_with("[bot]")))
        .filter_map(|r| {
            let verdict = match r.state.as_str() {
                "APPROVED" => ReviewVerdict::Approve,
                "CHANGES_REQUESTED" => ReviewVerdict::RequestChanges,
                "COMMENTED" => ReviewVerdict::Comment,
                _ => return None,
            };
            let comments: Vec<ReviewComment> = comments
                .iter()
                .filter(|c| c.pull_request_review_id == Some(r.id))
                .map(|c| {
                    let end = c.line.or(c.original_line).unwrap_or(0);
                    match c.start_line.filter(|s| *s > 0 && *s < end) {
                        Some(start) => ReviewComment {
                            file: c.path.clone(),
                            line: start,
                            end_line: Some(end),
                            body: c.body.clone(),
                        },
                        None => ReviewComment { file: c.path.clone(), line: end, end_line: None, body: c.body.clone() },
                    }
                })
                .collect();
            let note = r.body.unwrap_or_default().trim().to_string();
            if verdict == ReviewVerdict::Comment && note.is_empty() && comments.is_empty() {
                return None;
            }
            Some(PrReview { id: r.id, verdict, note, comments })
        })
        .collect();
    out.sort_by_key(|r| r.id);
    out
}

/// The PR number in `.../pull/<n>`.
fn pr_number(url: &str) -> Option<&str> {
    let n = url.split("/pull/").nth(1)?.split(['/', '?', '#']).next()?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(n)
}

/// `owner/repo` from a GitHub remote URL (https or ssh), else None.
pub fn repo_slug(remote_url: &str) -> Option<String> {
    let rest = remote_url
        .strip_prefix("https://github.com/")
        .or_else(|| remote_url.strip_prefix("http://github.com/"))
        .or_else(|| remote_url.strip_prefix("git@github.com:"))
        .or_else(|| remote_url.strip_prefix("ssh://git@github.com/"))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    (!owner.is_empty() && !repo.is_empty() && parts.next().is_none()).then(|| format!("{owner}/{repo}"))
}

/// Is this machine set up to talk to GitHub (for Settings)?
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Account {
    /// The GitHub CLI isn't installed.
    NoCli,
    /// Installed, not signed in.
    SignedOut,
    /// Signed in to github.com as this user.
    SignedIn(String),
}

/// Ask `gh` who is signed in to github.com. Slow-ish (a network call):
/// call it off the UI thread.
pub fn account() -> Account {
    let out = crate::proc::command("gh").args(["auth", "status", "--hostname", "github.com"]).output();
    match out {
        Err(_) => Account::NoCli,
        Ok(o) => {
            // gh prints the status to stderr on older versions, stdout on newer.
            let text = format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            match signed_in_user(&text) {
                Some(user) if o.status.success() => Account::SignedIn(user),
                _ => Account::SignedOut,
            }
        }
    }
}

/// The user in `gh auth status` output: "Logged in to github.com account
/// NAME (keyring)" (gh 2.40+) or "Logged in to github.com as NAME (...)".
fn signed_in_user(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let rest = l.split("Logged in to github.com").nth(1)?.trim_start();
        let rest = rest.strip_prefix("account ").or_else(|| rest.strip_prefix("as "))?;
        let user = rest.split_whitespace().next()?.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        (!user.is_empty()).then(|| user.to_string())
    })
}

/// The command that signs in, for a terminal (it opens the browser).
pub const SIGN_IN: &str = "gh auth login --hostname github.com --web --git-protocol https";

/// The real host: the `gh` CLI.
pub struct GhCli;

fn gh(repo: &Path, args: &[&str]) -> Result<String> {
    let out = crate::proc::command("gh")
        .args(args)
        .current_dir(repo)
        .output()
        .context("running gh (install the GitHub CLI and run `gh auth login`)")?;
    if !out.status.success() {
        bail!("gh {} failed: {}", args.first().copied().unwrap_or(""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    url: String,
    state: String,
    #[serde(default)]
    mergeable: String,
    #[serde(default)]
    merge_commit: Option<GhCommit>,
}

#[derive(Deserialize)]
struct GhCommit {
    oid: String,
}

/// One entry of `gh pr checks --json name,state,bucket,link`.
#[derive(Deserialize)]
struct GhCheck {
    name: String,
    #[serde(default)]
    bucket: String,
    #[serde(default)]
    link: String,
}

/// Fold `gh pr checks` JSON into one verdict. Failing beats pending (the
/// coder can start on it now); skipped and cancelled checks don't count.
/// Anything unreadable is `None`: CI trouble must never block merging.
fn parse_checks(json: &str) -> Checks {
    let Ok(all) = serde_json::from_str::<Vec<GhCheck>>(json) else { return Checks::None };
    let failed: Vec<FailedCheck> = all
        .iter()
        .filter(|c| c.bucket == "fail")
        .map(|c| FailedCheck { name: c.name.clone(), link: c.link.clone() })
        .collect();
    if !failed.is_empty() {
        Checks::Failing(failed)
    } else if all.iter().any(|c| c.bucket == "pending") {
        Checks::Pending
    } else if all.iter().any(|c| c.bucket == "pass") {
        Checks::Passing
    } else {
        Checks::None
    }
}

/// The Actions run id in a check link: `.../actions/runs/<id>/job/<id>`.
fn run_id(link: &str) -> Option<&str> {
    let id = link.split("/actions/runs/").nth(1)?.split(['/', '?']).next()?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// The last `n` lines of `text`.
fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn parse_state(pr: &GhPr, checks: Checks) -> PrState {
    match pr.state.as_str() {
        "MERGED" => PrState::Merged { commit: pr.merge_commit.as_ref().map(|c| c.oid.chars().take(12).collect()) },
        "CLOSED" => PrState::Closed,
        _ => PrState::Open { conflicting: pr.mergeable == "CONFLICTING", checks },
    }
}

const FIELDS: &str = "url,state,mergeable,mergeCommit";

impl GhCli {
    /// CI state of a PR. `gh pr checks` exits non-zero when checks are
    /// pending (8) or failing (1) but still prints the JSON, so the exit
    /// code is ignored. Any trouble reads as "no checks".
    fn checks(&self, repo: &Path, url: &str) -> Checks {
        let out = crate::proc::command("gh")
            .args(["pr", "checks", url, "--json", "name,state,bucket,link"])
            .current_dir(repo)
            .output();
        match out {
            Ok(o) => parse_checks(&String::from_utf8_lossy(&o.stdout)),
            Err(_) => Checks::None,
        }
    }
}

impl CodeHost for GhCli {
    fn ready(&self, repo: &Path, remote_url: &str) -> std::result::Result<(), String> {
        if !remote_url.contains("github") {
            return Err(format!("{remote_url} isn't a GitHub repository (Dibber's PRs need GitHub)"));
        }
        match crate::proc::command("gh").args(["auth", "status"]).current_dir(repo).output() {
            Err(_) => Err("the GitHub CLI (gh) isn't installed".into()),
            Ok(o) if !o.status.success() => Err("the GitHub CLI (gh) isn't logged in".into()),
            Ok(_) => Ok(()),
        }
    }

    fn open_pr(&self, repo: &Path, pr: &NewPr) -> Result<String> {
        // Re-use an open PR for this branch (e.g. after a restart or a fix round).
        if let Ok(json) = gh(repo, &["pr", "view", pr.branch, "--json", FIELDS])
            && let Ok(existing) = serde_json::from_str::<GhPr>(&json)
            && matches!(parse_state(&existing, Checks::None), PrState::Open { .. })
        {
            return Ok(existing.url);
        }
        let out = gh(
            repo,
            &["pr", "create", "--base", pr.base, "--head", pr.branch, "--title", pr.title, "--body", pr.body],
        )?;
        // gh prints the new PR's URL as its last line.
        out.lines()
            .rev()
            .map(str::trim)
            .find(|l| l.starts_with("http"))
            .map(str::to_string)
            .context("gh pr create didn't print a PR URL")
    }

    fn update_pr_body(&self, repo: &Path, url: &str, body: &str) -> Result<()> {
        gh(repo, &["pr", "edit", url, "--body", body]).map(|_| ())
    }

    fn pr_state(&self, repo: &Path, url: &str) -> Result<PrState> {
        let json = gh(repo, &["pr", "view", url, "--json", FIELDS])?;
        let pr: GhPr = serde_json::from_str(&json).context("reading gh pr view output")?;
        let checks = if pr.state == "OPEN" { self.checks(repo, url) } else { Checks::None };
        Ok(parse_state(&pr, checks))
    }

    fn reviews(&self, repo: &Path, url: &str) -> Result<Vec<PrReview>> {
        let n = pr_number(url).with_context(|| format!("no pull request number in {url}"))?;
        let api = |what: &str| gh(repo, &["api", "--paginate", &format!("repos/{{owner}}/{{repo}}/pulls/{n}/{what}")]);
        Ok(parse_reviews(&api("reviews")?, &api("comments")?, 0))
    }

    fn merge_pr(&self, repo: &Path, url: &str) -> Result<()> {
        gh(repo, &["pr", "merge", url, "--merge"]).map(|_| ())
    }

    fn failed_log(&self, repo: &Path, check: &FailedCheck) -> Result<Option<String>> {
        let Some(id) = run_id(&check.link) else { return Ok(None) };
        let log = gh(repo, &["run", "view", id, "--log-failed"])?;
        Ok(Some(tail(&log, 60)).filter(|t| !t.trim().is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_who_is_signed_in() {
        let new = "github.com\n  ✓ Logged in to github.com account octo-cat (keyring)\n  - Active account: true\n";
        assert_eq!(signed_in_user(new).as_deref(), Some("octo-cat"));
        let old = "github.com\n  ✓ Logged in to github.com as hubot (oauth_token)\n";
        assert_eq!(signed_in_user(old).as_deref(), Some("hubot"));
        let out = "You are not logged into any GitHub hosts. To log in, run: gh auth login\n";
        assert_eq!(signed_in_user(out), None);
    }

    fn pr(json: &str) -> PrState {
        parse_state(&serde_json::from_str(json).unwrap(), Checks::None)
    }

    #[test]
    fn parses_github_remotes() {
        assert_eq!(repo_slug("https://github.com/loam/dibber.git").as_deref(), Some("loam/dibber"));
        assert_eq!(repo_slug("git@github.com:loam/dibber.git").as_deref(), Some("loam/dibber"));
        assert_eq!(repo_slug("ssh://git@github.com/loam/dibber").as_deref(), Some("loam/dibber"));
        assert_eq!(repo_slug("https://gitlab.com/loam/dibber.git"), None);
        assert_eq!(repo_slug("C:/tmp/remote"), None);
    }

    #[test]
    fn reads_gh_pr_view_output() {
        assert_eq!(
            pr(r#"{"url":"u","state":"OPEN","mergeable":"MERGEABLE","mergeCommit":null}"#),
            PrState::Open { conflicting: false, checks: Checks::None }
        );
        assert_eq!(
            pr(r#"{"url":"u","state":"OPEN","mergeable":"CONFLICTING"}"#),
            PrState::Open { conflicting: true, checks: Checks::None }
        );
        assert_eq!(
            pr(r#"{"url":"u","state":"OPEN","mergeable":"UNKNOWN"}"#),
            PrState::Open { conflicting: false, checks: Checks::None }
        );
        assert_eq!(
            pr(r#"{"url":"u","state":"MERGED","mergeable":"UNKNOWN","mergeCommit":{"oid":"0123456789abcdef0123"}}"#),
            PrState::Merged { commit: Some("0123456789ab".into()) }
        );
        assert_eq!(pr(r#"{"url":"u","state":"CLOSED","mergeable":"UNKNOWN"}"#), PrState::Closed);
    }

    #[test]
    fn folds_gh_pr_checks_into_one_verdict() {
        let pass = r#"{"name":"build","state":"SUCCESS","bucket":"pass","link":"l1"}"#;
        let pending = r#"{"name":"lint","state":"IN_PROGRESS","bucket":"pending","link":"l2"}"#;
        let fail = r#"{"name":"test","state":"FAILURE","bucket":"fail","link":"https://github.com/o/r/actions/runs/42/job/7"}"#;
        let skip = r#"{"name":"deploy","state":"SKIPPED","bucket":"skipping","link":""}"#;
        assert_eq!(parse_checks(&format!("[{pass},{skip}]")), Checks::Passing);
        assert_eq!(parse_checks(&format!("[{pass},{pending}]")), Checks::Pending);
        assert_eq!(
            parse_checks(&format!("[{pass},{pending},{fail}]")),
            Checks::Failing(vec![FailedCheck {
                name: "test".into(),
                link: "https://github.com/o/r/actions/runs/42/job/7".into()
            }]),
            "a failure wins over pending"
        );
        assert_eq!(parse_checks("[]"), Checks::None);
        assert_eq!(parse_checks(&format!("[{skip}]")), Checks::None);
        assert_eq!(parse_checks("no checks reported on the 'x' branch"), Checks::None);
    }

    const REVIEWS: &str = r#"[
      {"id":10,"user":{"login":"pm","type":"User"},"body":"Please fix","state":"CHANGES_REQUESTED"},
      {"id":11,"user":{"login":"copilot[bot]","type":"Bot"},"body":"nit","state":"COMMENTED"},
      {"id":12,"user":{"login":"pm","type":"User"},"body":"","state":"COMMENTED"},
      {"id":13,"user":{"login":"pm","type":"User"},"body":"","state":"PENDING"},
      {"id":14,"user":{"login":"pm","type":"User"},"body":"Looks good","state":"APPROVED"}
    ]"#;
    const COMMENTS: &str = r#"[
      {"id":1,"pull_request_review_id":10,"path":"src/a.rs","line":7,"original_line":7,"start_line":null,"body":"rename"},
      {"id":2,"pull_request_review_id":10,"path":"src/b.rs","line":null,"original_line":4,"start_line":2,"body":"outdated range"},
      {"id":3,"pull_request_review_id":12,"path":"src/c.rs","line":9,"body":"on a plain comment"}
    ]"#;

    #[test]
    fn maps_a_github_review_onto_the_three_outcomes() {
        let r = parse_reviews(REVIEWS, COMMENTS, 0);
        let ids: Vec<u64> = r.iter().map(|r| r.id).collect();
        assert_eq!(ids, [10, 12, 14], "bots and pending reviews are skipped, an empty comment with no lines too");
        assert_eq!(r[0].verdict, ReviewVerdict::RequestChanges);
        assert_eq!(r[0].note, "Please fix");
        assert_eq!(
            r[0].comments,
            [
                ReviewComment { file: "src/a.rs".into(), line: 7, end_line: None, body: "rename".into() },
                ReviewComment { file: "src/b.rs".into(), line: 2, end_line: Some(4), body: "outdated range".into() },
            ]
        );
        assert_eq!((r[1].verdict, r[1].comments.len()), (ReviewVerdict::Comment, 1));
        assert_eq!(r[2].verdict, ReviewVerdict::Approve);
    }

    #[test]
    fn only_reviews_newer_than_the_last_handled_one() {
        assert_eq!(parse_reviews(REVIEWS, COMMENTS, 12).len(), 1);
        assert!(parse_reviews(REVIEWS, COMMENTS, 14).is_empty());
        assert!(parse_reviews("not json", "", 0).is_empty());
    }

    #[test]
    fn reads_paginated_output_and_pr_numbers() {
        let a = r#"[{"id":1,"user":{"login":"a","type":"User"},"body":"x","state":"APPROVED"}]"#;
        let b = r#"[{"id":2,"user":{"login":"a","type":"User"},"body":"y","state":"APPROVED"}]"#;
        assert_eq!(parse_reviews(&format!("{a}{b}"), "[]", 0).len(), 2);
        assert_eq!(pr_number("https://github.com/o/r/pull/42"), Some("42"));
        assert_eq!(pr_number("https://github.com/o/r/pull/42/files"), Some("42"));
        assert_eq!(pr_number("https://github.com/o/r"), None);
    }

    #[test]
    fn finds_the_run_and_the_log_tail() {
        assert_eq!(run_id("https://github.com/o/r/actions/runs/42/job/7"), Some("42"));
        assert_eq!(run_id("https://github.com/o/r/actions/runs/42"), Some("42"));
        assert_eq!(run_id("https://ci.example.com/build/9"), None);
        assert_eq!(tail("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail("a", 60), "a");
    }
}
