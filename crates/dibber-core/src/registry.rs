//! Package registries, read through their APIs.
//!
//! Agents look up versions more than anything else on the web, and a package's
//! web page is a poor place for it: npmjs.com refuses programs, and the full
//! answer of a registry is tens of thousands of tokens of file hashes. So a
//! link to a package page is read from the registry's API, and only what a
//! version choice needs is kept. Other pages are none of this file's business.

use serde_json::Value;
use url::Url;

/// The registry's API address for a package page, if `url` is one we know.
pub fn api_url(url: &Url) -> Option<Url> {
    let parts: Vec<&str> = url.path_segments()?.filter(|p| !p.is_empty()).collect();
    let api = match (url.host_str()?, parts.as_slice()) {
        ("www.npmjs.com" | "npmjs.com", ["package", rest @ ..]) => {
            let (name, rest) = npm_name(rest)?;
            let version = match rest {
                ["v", v, ..] => v,
                _ => "latest",
            };
            format!("https://registry.npmjs.org/{name}/{version}")
        }
        // Without a version this lists every release ever made: many megabytes.
        ("registry.npmjs.org", all) => match npm_name(all)? {
            (name, []) => format!("https://registry.npmjs.org/{name}/latest"),
            _ => return None,
        },
        ("pypi.org", ["project", name]) => format!("https://pypi.org/pypi/{name}/json"),
        ("pypi.org", ["project", name, version]) => format!("https://pypi.org/pypi/{name}/{version}/json"),
        ("crates.io", ["crates", name, ..]) => format!("https://crates.io/api/v1/crates/{name}"),
        _ => return None,
    };
    Url::parse(&api).ok()
}

/// A package name (`react`, `@types/node`) and the path parts after it.
fn npm_name<'a, 'b>(parts: &'b [&'a str]) -> Option<(String, &'b [&'a str])> {
    match parts {
        ["-", ..] | [] => None,
        [scope, name, rest @ ..] if scope.starts_with('@') => Some((format!("{scope}/{name}"), rest)),
        // One path part with the slash encoded: `@types%2fnode`.
        [name, rest @ ..] => Some((name.to_string(), rest)),
    }
}

/// What a version choice needs from a registry's answer. None when `url` isn't
/// a registry's API or the answer has another shape: then it is kept whole.
pub fn facts(url: &str, body: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let read = match url.host_str()? {
        "registry.npmjs.org" => npm,
        "pypi.org" => pypi,
        "crates.io" => crates,
        _ => return None,
    };
    read(&serde_json::from_str(body).ok()?)
}

/// `label: value`, unless there is nothing to say. Maps become `a 1, b 2`.
fn line(out: &mut Vec<String>, label: &str, v: &Value) {
    let text = match v {
        Value::Null => return,
        Value::String(s) => s.trim().to_string(),
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        Value::Object(m) => {
            m.iter().map(|(k, v)| format!("{k} {}", v.as_str().unwrap_or_default())).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    };
    if !text.is_empty() {
        out.push(format!("{label}: {text}"));
    }
}

fn npm(v: &Value) -> Option<String> {
    let mut out = vec![format!("{} {}", v["name"].as_str()?, v["version"].as_str()?)];
    line(&mut out, "DEPRECATED", &v["deprecated"]);
    line(&mut out, "description", &v["description"]);
    line(&mut out, "engines", &v["engines"]);
    line(&mut out, "peer dependencies", &v["peerDependencies"]);
    line(&mut out, "commands", &Value::from(v["bin"].as_object().map(|b| b.keys().cloned().collect::<Vec<_>>())));
    line(&mut out, "license", &v["license"]);
    line(&mut out, "homepage", &v["homepage"]);
    Some(out.join("\n"))
}

fn pypi(v: &Value) -> Option<String> {
    let info = &v["info"];
    let mut out = vec![format!("{} {}", info["name"].as_str()?, info["version"].as_str()?)];
    if info["yanked"] == true {
        out.push("YANKED: don't use this version".into());
    }
    line(&mut out, "released", &v["urls"][0]["upload_time"]);
    line(&mut out, "description", &info["summary"]);
    line(&mut out, "requires Python", &info["requires_python"]);
    // Extras are most of the list and rarely matter for the choice.
    let needs: Option<Vec<&str>> = info["requires_dist"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).filter(|d| !d.contains("extra ==")).collect());
    line(&mut out, "requires", &Value::from(needs));
    line(&mut out, "license", &info["license_expression"]);
    line(&mut out, "links", &info["project_urls"]);
    Some(out.join("\n"))
}

fn crates(v: &Value) -> Option<String> {
    let c = &v["crate"];
    // No stable release yet: the newest there is.
    let version = c["max_stable_version"].as_str().or(c["max_version"].as_str())?;
    let mut out = vec![format!("{} {version}", c["id"].as_str()?)];
    line(&mut out, "description", &c["description"]);
    if let Some(r) = v["versions"].as_array().and_then(|a| a.iter().find(|r| r["num"] == version)) {
        line(&mut out, "released", &r["created_at"]);
        line(&mut out, "minimum Rust", &r["rust_version"]);
        line(&mut out, "edition", &r["edition"]);
        line(&mut out, "license", &r["license"]);
        line(
            &mut out,
            "features",
            &Value::from(r["features"].as_object().map(|f| f.keys().cloned().collect::<Vec<_>>())),
        );
    }
    line(&mut out, "documentation", &c["documentation"]);
    line(&mut out, "repository", &c["repository"]);
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn api(url: &str) -> Option<String> {
        api_url(&Url::parse(url).unwrap()).map(|u| u.to_string())
    }

    #[test]
    fn package_pages_are_read_from_the_registry() {
        for (page, want) in [
            ("https://www.npmjs.com/package/vite", "https://registry.npmjs.org/vite/latest"),
            ("https://www.npmjs.com/package/@types/node", "https://registry.npmjs.org/@types/node/latest"),
            ("https://npmjs.com/package/react/v/19.0.0", "https://registry.npmjs.org/react/19.0.0"),
            ("https://www.npmjs.com/package/vite?activeTab=versions", "https://registry.npmjs.org/vite/latest"),
            ("https://registry.npmjs.org/vite", "https://registry.npmjs.org/vite/latest"),
            (
                "https://registry.npmjs.org/@vitejs%2Fplugin-react",
                "https://registry.npmjs.org/@vitejs%2Fplugin-react/latest",
            ),
            ("https://pypi.org/project/ruff/", "https://pypi.org/pypi/ruff/json"),
            ("https://crates.io/crates/serde/1.0.0", "https://crates.io/api/v1/crates/serde"),
        ] {
            assert_eq!(api(page).as_deref(), Some(want), "{page}");
        }
        for page in [
            "https://registry.npmjs.org/vite/7.0.0",
            "https://registry.npmjs.org/-/package/vite/dist-tags",
            "https://registry.npmjs.org/-/v1/search?text=vite",
            "https://www.npmjs.com/search?q=vite",
            "https://pypi.org/search/?q=ruff",
            "https://vite.dev/guide/",
        ] {
            assert_eq!(api(page), None, "{page}");
        }
    }

    #[test]
    fn keeps_what_a_version_choice_needs() {
        let npm = json!({
            "name": "plugin", "version": "5.0.1", "engines": {"node": ">=20"}, "peerDependencies": {"vite": "^8"},
            "dist": {"shasum": "abc"}, "devDependencies": {"x": "1"}, "bin": {"plug": "bin/plug.js"}
        });
        let text = facts("https://registry.npmjs.org/plugin/latest", &npm.to_string()).unwrap();
        assert_eq!(text, "plugin 5.0.1\nengines: node >=20\npeer dependencies: vite ^8\ncommands: plug");

        let pypi = json!({
            "info": {"name": "tool", "version": "2.1", "requires_python": ">=3.10",
                     "requires_dist": ["click>=8", "sphinx; extra == \"docs\""]},
            "urls": [{"upload_time": "2026-01-02T03:04:05"}], "releases": {"1.0": []}
        });
        let text = facts("https://pypi.org/pypi/tool/json", &pypi.to_string()).unwrap();
        assert_eq!(text, "tool 2.1\nreleased: 2026-01-02T03:04:05\nrequires Python: >=3.10\nrequires: click>=8");

        let krate = json!({
            "crate": {"id": "thing", "max_version": "2.0.0-rc.1", "max_stable_version": "1.4.0"},
            "versions": [{"num": "2.0.0-rc.1"}, {"num": "1.4.0", "rust_version": "1.85", "features": {"std": []}}]
        });
        let text = facts("https://crates.io/api/v1/crates/thing", &krate.to_string()).unwrap();
        assert_eq!(text, "thing 1.4.0\nminimum Rust: 1.85\nfeatures: std");
    }

    #[test]
    fn anything_else_is_kept_whole() {
        assert_eq!(facts("https://example.com/a.json", r#"{"name":"a","version":"1"}"#), None);
        assert_eq!(facts("https://registry.npmjs.org/-/package/vite/dist-tags", r#"{"latest":"8.0.0"}"#), None);
        assert_eq!(facts("https://registry.npmjs.org/vite/latest", "not json"), None);
    }
}
