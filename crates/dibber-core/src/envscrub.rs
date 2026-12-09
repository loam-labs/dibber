//! The environment agent-controlled commands run with.
//!
//! Agents read web pages and run shell commands, so a prompt injection must
//! not be able to `echo $OPENAI_API_KEY`. Commands therefore start from
//! Dibber's own environment with the secrets taken out: the keys named in the
//! config's providers, well-known credential names, and anything that looks
//! like one by name. Everything else (PATH, HOME, SystemRoot, proxies...) stays
//! so builds and tests keep working. A project can let one through with
//! `[env] pass = ["NAME"]`.
//!
//! This is only for commands the agents or the project control (`run_command`,
//! checks, `[preview]`, the Run button). Dibber's own `git`, `gh` and `docker`
//! keep the full environment: `gh` needs `GH_TOKEN`.

use std::collections::BTreeSet;

/// Names that are always secret.
const KNOWN: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "HF_TOKEN",
    "HUGGING_FACE_HUB_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "PYPI_TOKEN",
    "DOCKER_PASSWORD",
    "SSH_AUTH_SOCK",
];

/// Names ending in one of these look like credentials.
const SUFFIXES: &[&str] = &["_API_KEY", "_TOKEN", "_SECRET", "_PASSWORD", "_PAT", "_ACCESS_KEY"];

/// What to remove beyond the built-in rules, and what to keep regardless.
#[derive(Clone, Debug, Default)]
pub struct EnvPolicy {
    /// Extra names to remove: the `api_key_env` of every configured provider.
    pub secret_vars: BTreeSet<String>,
    /// The project's `[env] pass`: kept even if a rule above would remove them.
    pub pass: BTreeSet<String>,
}

/// Names compare case-insensitively (Windows environment names are).
fn upper<'a>(names: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    names.into_iter().map(|n| n.trim().to_uppercase()).filter(|n| !n.is_empty()).collect()
}

impl EnvPolicy {
    /// Scrub the named secret variables, except those listed in `pass`.
    pub fn new(secret_vars: &BTreeSet<String>, pass: &[String]) -> Self {
        Self { secret_vars: upper(secret_vars), pass: upper(pass) }
    }

    /// Would a command get the variable `name`?
    fn keeps(&self, name: &str) -> bool {
        let name = name.to_uppercase();
        if self.pass.contains(&name) {
            return true;
        }
        let secret = self.secret_vars.contains(&name)
            || KNOWN.contains(&name.as_str())
            || SUFFIXES.iter().any(|s| name.ends_with(s))
            || name.contains("SECRET")
            || name.contains("PASSWORD")
            || name.starts_with("DIBBER_");
        !secret
    }
}

/// Dibber's own environment. (Names or values that aren't valid Unicode are
/// skipped rather than panicking like `std::env::vars`.)
pub fn current() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
}

/// `base` without the variables the policy removes.
pub fn scrubbed(base: impl Iterator<Item = (String, String)>, policy: &EnvPolicy) -> Vec<(String, String)> {
    // Callers may build the policy by hand, so normalize the names here too.
    let policy = EnvPolicy { secret_vars: upper(&policy.secret_vars), pass: upper(&policy.pass) };
    base.filter(|(name, _)| policy.keeps(name)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(names: &[&str]) -> Vec<(String, String)> {
        names.iter().map(|n| (n.to_string(), "v".to_string())).collect()
    }

    fn kept(names: &[&str], policy: &EnvPolicy) -> Vec<String> {
        scrubbed(kv(names).into_iter(), policy).into_iter().map(|(k, _)| k).collect()
    }

    #[test]
    fn removes_configured_known_and_pattern_names_in_any_case() {
        let named: BTreeSet<String> = ["MY_PROVIDER_KEY".to_string()].into_iter().collect();
        let policy = EnvPolicy::new(&named, &[]);
        let all = [
            "my_provider_key", // named by a provider (case differs)
            "OPENAI_API_KEY",
            "gh_token",
            "SSH_AUTH_SOCK",
            "My_Api_Key",
            "SOME_SERVICE_TOKEN",
            "DB_PASSWORD",
            "CLIENT_SECRET",
            "DEPLOY_PAT",
            "FOO_ACCESS_KEY",
            "MY_SECRET_THING",
            "PASSWORD_FILE",
            "DIBBER_HOME",
            "DIBBER_TEST_X",
        ];
        assert_eq!(kept(&all, &policy), Vec::<String>::new());
    }

    #[test]
    fn keeps_everything_else() {
        let ok = [
            "PATH",
            "Path",
            "HOME",
            "USERPROFILE",
            "SystemRoot",
            "TEMP",
            "LANG",
            "HTTP_PROXY",
            "https_proxy",
            "PATHEXT",
            "ComSpec",
        ];
        assert_eq!(kept(&ok, &EnvPolicy::default()).len(), ok.len());
    }

    #[test]
    fn pass_wins_over_removal() {
        let policy = EnvPolicy::new(&BTreeSet::new(), &["npm_token".to_string(), "GH_TOKEN".to_string()]);
        assert_eq!(kept(&["NPM_TOKEN", "GH_TOKEN", "OPENAI_API_KEY"], &policy), ["NPM_TOKEN", "GH_TOKEN"]);
    }
}
